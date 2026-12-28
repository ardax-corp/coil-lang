//! A function's code, translated from the stack machine's to one of three
//! operands: a value on WebAssembly's stack is the frame word it was read
//! from, or a constant, until something needs it elsewhere.

use crate::module::{Module, Reader, Ty, Watch};

/// An instruction: what `d`, `a` and `b` are is up to its code. A code
/// under `0x600` is a WebAssembly opcode and what is done with its result
/// ([`IMM`], [`BR`], [`BRN`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Op {
    pub code: u16,
    pub d: u32,
    pub a: u32,
    pub b: u32,
}

impl Op {
    fn new(code: u16, d: u32, a: u32, b: u32) -> Self {
        Self { code, d, a, b }
    }

    pub fn wide(self) -> u64 {
        u64::from(self.a) | u64::from(self.b) << 32
    }
}

/// The right operand is `b` itself, sign extended.
const IMM: u16 = 0x100;
/// A comparison that branches to `d` when it holds, or when it does not.
const BR: u16 = 0x200;
const BRN: u16 = 0x400;
/// The SIMD instructions, and the ones after `0xfc`.
pub(crate) const SIMD: u16 = 0x1000;
pub(crate) const FC: u16 = 0x2000;

/// The interpreter's own.
pub(crate) mod own {
    pub const CONST: u16 = 0x3000;
    pub const MOVE: u16 = 0x3001;
    pub const MOVE2: u16 = 0x3002;
    pub const JUMP: u16 = 0x3003;
    pub const JUMP_IF: u16 = 0x3004;
    pub const JUMP_IFN: u16 = 0x3005;
    /// To the instruction `min(a, b)` past the next.
    pub const TABLE: u16 = 0x3006;
    /// `d`: the function; `a`: its first argument, and its result.
    pub const CALL: u16 = 0x3007;
    pub const CALL_HOST: u16 = 0x3008;
    /// `d`: the type; `b`: the table index.
    pub const CALL_INDIRECT: u16 = 0x3009;
    pub const TAIL: u16 = 0x300a;
    /// `d` words from `a` on, to the frame's start.
    pub const RETURN: u16 = 0x300b;
    pub const RETURN1: u16 = 0x300c;
    pub const UNREACHABLE: u16 = 0x300d;
    /// `d = c ? a : b`, with `c` the next instruction's `a`.
    pub const SELECT: u16 = 0x300e;
    pub const SELECT2: u16 = 0x300f;
    pub const GLOBAL_GET: u16 = 0x3010;
    pub const GLOBAL_SET: u16 = 0x3011;
    pub const FUEL: u16 = 0x3012;
    pub const HOOK: u16 = 0x3013;
}

pub(crate) struct Code {
    pub ops: Vec<Op>,
    /// The words of its frame.
    pub words: u32,
    /// Those of its parameters, and of its other locals after them, which
    /// start as zeros.
    pub params: u32,
    pub locals: u32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Src {
    Slot(u32),
    Const(u64),
}

/// A value of the stack.
#[derive(Clone, Copy, Debug)]
struct Entry {
    src: Src,
    ty: Ty,
    /// Its place in the frame when it is needed in one.
    home: u32,
    /// Its upper 32 bits are zero. An `i32`'s may hold anything: who reads
    /// one looks at the lower half only.
    clean: bool,
}

#[derive(PartialEq)]
enum Kind {
    Block,
    Loop(u32),
    /// The jump to its `else`.
    If(Option<usize>),
}

struct Label {
    kind: Kind,
    height: usize,
    result: Option<Ty>,
    /// The jumps to its end.
    jumps: Vec<usize>,
    /// It began in code that is never reached.
    dead: bool,
}

struct Translate<'m, 'b> {
    m: &'m Module,
    r: Reader<'b>,
    ops: Vec<Op>,
    stack: Vec<Entry>,
    labels: Vec<Label>,
    /// Each local's word and type.
    locals: Vec<(u32, Ty)>,
    results: Vec<Ty>,
    /// The first word after the locals.
    base: u32,
    words: u32,
    dead: bool,
    /// The last instruction, when it writes a frame word: that word.
    last: Option<u32>,
    watch: Watch,
}

pub(crate) fn translate(m: &Module, bytes: &[u8], at: usize, ty: u32, watch: Watch) -> Result<Code, String> {
    let ty = &m.types[ty as usize];
    let mut r = Reader { b: bytes, at };
    let mut locals = Vec::new();
    let mut words = 0;
    for &t in &ty.params {
        locals.push((words, t));
        words += t.words();
    }
    let params = words;
    for _ in 0..r.u()? {
        let n = r.u()?;
        let t = Ty::of(r.byte()?)?;
        if n > 1 << 20 || locals.len() > 1 << 20 {
            return Err("too many locals".to_string());
        }
        for _ in 0..n {
            locals.push((words, t));
            words += t.words();
        }
    }
    let results: u32 = ty.results.iter().map(|t| t.words()).sum();
    let mut t = Translate {
        m,
        r,
        ops: Vec::new(),
        stack: Vec::new(),
        labels: vec![Label { kind: Kind::Block, height: 0, result: None, jumps: Vec::new(), dead: false }],
        locals,
        results: ty.results.clone(),
        base: words,
        words: words.max(results),
        dead: false,
        last: None,
        watch,
    };
    if let Some(h) = watch.hook {
        t.op(own::HOOK, h, 0, 0);
    }
    if watch.counts {
        t.op(own::FUEL, 0, 0, 0);
    }
    while !t.labels.is_empty() {
        t.step()?;
    }
    if t.r.at != bytes.len() {
        return Err("code past a function's end".to_string());
    }
    Ok(Code { ops: t.ops, words: t.words, params, locals: words - params })
}

/// The comparison of integers that holds when `op` does not.
fn inverse(op: u16) -> Option<u16> {
    Some(match op {
        0x46 | 0x51 | 0x5b | 0x61 => op + 1,
        0x47 | 0x52 | 0x5c | 0x62 => op - 1,
        // lt_s lt_u gt_s gt_u le_s le_u ge_s ge_u
        0x48 | 0x49 | 0x53 | 0x54 => op + 6,
        0x4e | 0x4f | 0x59 | 0x5a => op - 6,
        0x4a | 0x4b | 0x55 | 0x56 => op + 2,
        0x4c | 0x4d | 0x57 | 0x58 => op - 2,
        _ => return None,
    })
}

fn is_compare(code: u16) -> bool {
    matches!(code & 0xff, 0x46..=0x4f | 0x51..=0x66) && code < BR
}

impl Translate<'_, '_> {
    fn op(&mut self, code: u16, d: u32, a: u32, b: u32) -> usize {
        self.ops.push(Op::new(code, d, a, b));
        self.last = None;
        self.ops.len() - 1
    }

    /// The word for the next value of the stack.
    fn top(&self) -> u32 {
        self.stack.last().map_or(self.base, |e| e.home + e.ty.words())
    }

    fn push(&mut self, src: Src, ty: Ty, clean: bool) {
        let home = self.top();
        self.words = self.words.max(home + ty.words());
        self.stack.push(Entry { src, ty, home, clean });
    }

    /// Emit an instruction whose result is the next value of the stack.
    fn def(&mut self, code: u16, ty: Ty, a: u32, b: u32) {
        let d = self.top();
        self.op(code, d, a, b);
        self.push(Src::Slot(d), ty, ty != Ty::I64);
        self.last = Some(d);
    }

    fn pop(&mut self) -> Result<Entry, String> {
        let floor = self.labels.last().map_or(0, |l| l.height);
        if self.stack.len() <= floor {
            return Err("a value is missing".to_string());
        }
        Ok(self.stack.pop().expect("above the floor"))
    }

    /// The word `e` is in.
    fn slot(&mut self, e: Entry) -> u32 {
        match e.src {
            Src::Slot(s) => s,
            Src::Const(v) => {
                self.constant(e.home, v);
                e.home
            }
        }
    }

    fn constant(&mut self, d: u32, v: u64) {
        self.op(own::CONST, d, v as u32, (v >> 32) as u32);
    }

    fn copy(&mut self, d: u32, e: Entry) {
        match e.src {
            Src::Slot(s) if s == d => {}
            Src::Slot(s) => {
                self.op(if e.ty == Ty::V128 { own::MOVE2 } else { own::MOVE }, d, s, 0);
            }
            Src::Const(v) => self.constant(d, v),
        }
    }

    /// Put stack value `i` in its place.
    fn settle(&mut self, i: usize) {
        let e = self.stack[i];
        if e.src != Src::Slot(e.home) {
            self.copy(e.home, e);
            self.stack[i].src = Src::Slot(e.home);
        }
    }

    /// The values that are still in locals, which code that runs or not
    /// may set.
    fn settle_locals(&mut self) {
        for i in 0..self.stack.len() {
            if matches!(self.stack[i].src, Src::Slot(s) if s != self.stack[i].home) {
                self.settle(i);
            }
        }
    }

    /// The last instruction, if it made `e` and nothing else holds it.
    fn made_by_last(&self, e: Entry) -> Option<Op> {
        match e.src {
            Src::Slot(s) if s >= self.base && self.last == Some(s) => self.ops.last().copied(),
            _ => None,
        }
    }

    fn set_local(&mut self, i: u32, tee: bool) -> Result<(), String> {
        let (d, ty) = *self.locals.get(i as usize).ok_or("no such local")?;
        let e = self.pop()?;
        let made = self.made_by_last(e).is_some();
        let last = self.ops.len();
        for k in 0..self.stack.len() {
            if self.stack[k].src == Src::Slot(d) {
                self.settle(k);
            }
        }
        if made && self.ops.len() == last {
            self.ops[last - 1].d = d;
            self.last = Some(d);
            if tee {
                self.push(Src::Slot(d), ty, e.clean);
            }
            return Ok(());
        }
        self.copy(d, e);
        if tee {
            self.push(e.src, ty, e.clean);
        }
        Ok(())
    }

    /// Jump where `cond` holds (or not); the target is filled in later.
    fn jump_if(&mut self, cond: Entry, when: bool) -> usize {
        if let Some(op) = self.made_by_last(cond)
            && is_compare(op.code)
        {
            self.ops.pop();
            return self.op(op.code | if when { BR } else { BRN }, 0, op.a, op.b);
        }
        let c = self.slot(cond);
        self.op(if when { own::JUMP_IF } else { own::JUMP_IFN }, 0, c, 0)
    }

    /// Where the values of label `depth` are when it is reached.
    fn label_home(&self, depth: usize) -> u32 {
        let h = self.labels[depth].height;
        if h == 0 { self.base } else { self.stack[h - 1].home + self.stack[h - 1].ty.words() }
    }

    fn jump_to(&mut self, at: usize, label: usize) {
        match self.labels[label].kind {
            Kind::Loop(start) => self.ops[at].d = start,
            _ => self.labels[label].jumps.push(at),
        }
    }

    fn label(&self, depth: u32) -> Result<usize, String> {
        (self.labels.len() - 1).checked_sub(depth as usize).ok_or("no such label".to_string())
    }

    /// A branch to `label` from here on, which nothing follows.
    fn branch(&mut self, label: usize) -> Result<(), String> {
        if label == 0 {
            return self.ret();
        }
        if self.labels[label].result.is_some() && !matches!(self.labels[label].kind, Kind::Loop(_)) {
            let e = *self.stack.last().ok_or("a branch without its value")?;
            let home = self.label_home(label);
            self.copy(home, e);
        }
        let at = self.op(own::JUMP, 0, 0, 0);
        self.jump_to(at, label);
        Ok(())
    }

    fn ret(&mut self) -> Result<(), String> {
        let n = self.results.len();
        let Some(first) = self.stack.len().checked_sub(n) else { return Err("a return without its value".to_string()) };
        if n == 1 && self.results[0] != Ty::V128 {
            let e = self.stack[first];
            let s = self.slot(e);
            self.op(own::RETURN1, 0, s, 0);
            return Ok(());
        }
        for i in first..self.stack.len() {
            let e = self.stack[i];
            self.copy(e.home, e);
        }
        let words = self.results.iter().map(|t| t.words()).sum();
        let a = if n == 0 { 0 } else { self.stack[first].home };
        self.op(own::RETURN, words, a, 0);
        Ok(())
    }

    /// The first word of the `n` arguments on the stack, each in its place.
    fn args(&mut self, n: usize) -> Result<u32, String> {
        let floor = self.labels.last().map_or(0, |l| l.height);
        let first = self.stack.len().checked_sub(n).filter(|f| *f >= floor).ok_or("an argument is missing")?;
        for i in first..self.stack.len() {
            self.settle(i);
        }
        let at = self.stack.get(first).map_or_else(|| self.top(), |e| e.home);
        self.stack.truncate(first);
        Ok(at)
    }

    fn call(&mut self, ty: u32, code: u16, d: u32, b: u32) -> Result<(), String> {
        let ty = self.m.types[ty as usize].clone();
        let a = self.args(ty.params.len())?;
        self.op(code, d, a, b);
        for &t in &ty.results {
            let home = self.top();
            self.push(Src::Slot(home), t, false);
        }
        // Its frame, at least its arguments and results, is past `a`.
        self.words = self.words.max(a + ty.param_words());
        Ok(())
    }

    fn block_type(&mut self) -> Result<Option<Ty>, String> {
        match self.r.byte()? {
            0x40 => Ok(None),
            b => Ty::of(b).map(Some).map_err(|_| "a block with a function's type".to_string()),
        }
    }

    fn begin(&mut self, kind: Kind, result: Option<Ty>) {
        self.labels.push(Label { kind, height: self.stack.len(), result, jumps: Vec::new(), dead: self.dead });
    }

    fn binary(&mut self, op: u8, ty: Ty) -> Result<(), String> {
        let (mut b, mut a) = (self.pop()?, self.pop()?);
        let commutes = matches!(op, 0x46 | 0x47 | 0x51 | 0x52 | 0x6a | 0x6c | 0x71..=0x73 | 0x7c | 0x7e | 0x83..=0x85);
        if commutes && matches!(a.src, Src::Const(_)) {
            std::mem::swap(&mut a, &mut b);
        }
        let int = matches!(a.ty, Ty::I32 | Ty::I64);
        if let Src::Const(v) = b.src
            && int
        {
            let v = if a.ty == Ty::I32 { v as u32 as i32 as i64 } else { v as i64 };
            // A comparison's result against zero.
            if v == 0
                && matches!(op, 0x46 | 0x47 | 0x51 | 0x52)
                && let Some(last) = self.made_by_last(a)
                && is_compare(last.code)
            {
                let flip = matches!(op, 0x46 | 0x51);
                let code = if flip { inverse(last.code & 0xff).map(|c| c | last.code & IMM) } else { Some(last.code) };
                if let Some(code) = code {
                    self.ops.last_mut().expect("the comparison").code = code;
                    self.push(a.src, ty, true);
                    return Ok(());
                }
            }
            if let Ok(imm) = i32::try_from(v) {
                let s = self.slot(a);
                // `a` may be a constant in the place its result goes to.
                self.def(u16::from(op) | IMM, ty, s, imm as u32);
                return Ok(());
            }
        }
        let (x, y) = (self.slot(a), self.slot(b));
        self.def(u16::from(op), ty, x, y);
        Ok(())
    }

    fn unary(&mut self, code: u16, ty: Ty) -> Result<(), String> {
        let a = self.pop()?;
        let s = self.slot(a);
        self.def(code, ty, s, 0);
        Ok(())
    }

    fn zero_test(&mut self, eq: u8, ty: Ty) -> Result<(), String> {
        self.push(Src::Const(0), ty, true);
        self.binary(eq, Ty::I32)
    }

    fn load(&mut self, code: u16, ty: Ty) -> Result<(), String> {
        let (_, offset) = (self.r.u()?, self.r.u()?);
        let a = self.pop()?;
        let s = self.slot(a);
        self.def(code, ty, s, offset);
        Ok(())
    }

    fn store(&mut self, code: u16) -> Result<(), String> {
        let (_, offset) = (self.r.u()?, self.r.u()?);
        let (v, a) = (self.pop()?, self.pop()?);
        let (a, v) = (self.slot(a), self.slot(v));
        self.op(code, v, a, offset);
        Ok(())
    }

    fn select(&mut self) -> Result<(), String> {
        let (c, b, a) = (self.pop()?, self.pop()?, self.pop()?);
        let (a_s, b_s, c_s) = (self.slot(a), self.slot(b), self.slot(c));
        let wide = a.ty == Ty::V128;
        self.three(if wide { own::SELECT2 } else { own::SELECT }, a.ty, a_s, b_s, c_s);
        Ok(())
    }

    /// An instruction of three operands, and its result on the stack.
    fn three(&mut self, code: u16, ty: Ty, a: u32, b: u32, c: u32) {
        let d = self.top();
        self.op(code, d, a, b);
        self.op(own::UNREACHABLE, 0, c, 0);
        self.push(Src::Slot(d), ty, false);
    }

    /// Skip an instruction that is never reached.
    fn skip(&mut self, op: u8) -> Result<(), String> {
        match op {
            0x02..=0x04 => {
                self.block_type()?;
                self.begin(Kind::Block, None);
            }
            0x05 => self.otherwise()?,
            0x0b => self.end()?,
            0x0c | 0x0d | 0x10 | 0x12 | 0x20..=0x24 | 0x3f | 0x40 | 0xd2 => {
                self.r.u()?;
            }
            0x11 | 0x13 | 0x28..=0x3e => {
                self.r.u()?;
                self.r.u()?;
            }
            0x0e => {
                for _ in 0..=self.r.u()? {
                    self.r.u()?;
                }
            }
            0x1c => {
                for _ in 0..self.r.u()? {
                    self.r.byte()?;
                }
            }
            0x41 | 0x42 => {
                self.r.s()?;
            }
            0x43 => {
                self.r.bytes::<4>()?;
            }
            0x44 => {
                self.r.bytes::<8>()?;
            }
            0xfc => match self.r.u()? {
                0..=7 => {}
                10 => {
                    self.r.bytes::<2>()?;
                }
                11 => {
                    self.r.byte()?;
                }
                sub => return Err(format!("instruction 0xfc {sub:#x}")),
            },
            0xfd => match self.r.u()? {
                0x00..=0x0b | 0x5c | 0x5d => {
                    self.r.u()?;
                    self.r.u()?;
                }
                0x0c | 0x0d => {
                    self.r.bytes::<16>()?;
                }
                0x15..=0x22 => {
                    self.r.byte()?;
                }
                0x54..=0x5b => {
                    self.r.u()?;
                    self.r.u()?;
                    self.r.byte()?;
                }
                _ => {}
            },
            _ => {}
        }
        Ok(())
    }

    fn otherwise(&mut self) -> Result<(), String> {
        let l = self.labels.len() - 1;
        if self.labels[l].dead {
            return Ok(());
        }
        if !matches!(self.labels[l].kind, Kind::If(_)) {
            return Err("an `else` without its `if`".to_string());
        }
        if !self.dead {
            self.branch(l)?;
        }
        let Kind::If(to_else) = std::mem::replace(&mut self.labels[l].kind, Kind::Block) else { unreachable!("checked") };
        self.stack.truncate(self.labels[l].height);
        self.dead = false;
        self.last = None;
        if let Some(at) = to_else {
            self.ops[at].d = self.ops.len() as u32;
        }
        Ok(())
    }

    fn end(&mut self) -> Result<(), String> {
        let l = self.labels.len() - 1;
        if l == 0 {
            if !self.dead {
                self.ret()?;
            }
            self.labels.pop();
            return Ok(());
        }
        let home = self.label_home(l);
        let result = self.labels[l].result;
        if !self.dead && let Some(ty) = result {
            let e = *self.stack.last().ok_or("a block without its value")?;
            debug_assert_eq!(e.ty.words(), ty.words());
            self.copy(home, e);
        }
        let label = self.labels.pop().expect("a label");
        if label.dead {
            return Ok(());
        }
        let here = self.ops.len() as u32;
        let mut reached = !self.dead;
        for at in label.jumps {
            self.ops[at].d = here;
            reached = true;
        }
        if let Kind::If(Some(at)) = label.kind {
            self.ops[at].d = here;
            reached = true;
        }
        self.stack.truncate(label.height);
        if reached && let Some(ty) = result {
            self.push(Src::Slot(home), ty, false);
        }
        self.dead = !reached;
        self.last = None;
        Ok(())
    }

    fn step(&mut self) -> Result<(), String> {
        let op = self.r.byte()?;
        if self.dead {
            return self.skip(op);
        }
        use Ty::{F32, F64, I32, I64};
        match op {
            0x00 => {
                self.op(own::UNREACHABLE, 0, 0, 0);
                self.dead = true;
            }
            0x01 => {}
            0x02 | 0x03 => {
                let t = self.block_type()?;
                self.settle_locals();
                self.last = None;
                self.begin(if op == 2 { Kind::Block } else { Kind::Loop(self.ops.len() as u32) }, t);
                if op == 3 && self.watch.counts {
                    self.op(own::FUEL, 0, 0, 0);
                }
            }
            0x04 => {
                let t = self.block_type()?;
                let c = self.pop()?;
                self.settle_locals();
                let at = self.jump_if(c, false);
                self.begin(Kind::If(Some(at)), t);
            }
            0x05 => self.otherwise()?,
            0x0b => self.end()?,
            0x0c => {
                let l = self.r.u()?;
                let l = self.label(l)?;
                self.branch(l)?;
                self.dead = true;
            }
            0x0d => {
                let l = self.r.u()?;
                let l = self.label(l)?;
                let c = self.pop()?;
                let plain = l != 0 && (self.labels[l].result.is_none() || matches!(self.labels[l].kind, Kind::Loop(_)));
                if plain {
                    let at = self.jump_if(c, true);
                    self.jump_to(at, l);
                } else {
                    let at = self.jump_if(c, false);
                    self.branch(l)?;
                    self.ops[at].d = self.ops.len() as u32;
                    self.last = None;
                }
            }
            0x0e => {
                let n = self.r.u()?;
                let depths: Vec<u32> = (0..=n).map(|_| self.r.u()).collect::<Result<_, _>>()?;
                let c = self.pop()?;
                let s = self.slot(c);
                self.op(own::TABLE, 0, s, n);
                let first = self.ops.len();
                for _ in 0..=n {
                    self.op(own::JUMP, 0, 0, 0);
                }
                for (i, d) in depths.into_iter().enumerate() {
                    let l = self.label(d)?;
                    if l != 0 && (self.labels[l].result.is_none() || matches!(self.labels[l].kind, Kind::Loop(_))) {
                        self.jump_to(first + i, l);
                    } else {
                        self.ops[first + i].d = self.ops.len() as u32;
                        self.branch(l)?;
                    }
                }
                self.dead = true;
            }
            0x0f => {
                self.ret()?;
                self.dead = true;
            }
            0x10 | 0x12 => {
                let f = self.r.u()?;
                let ty = self.m.func_ty(f)?;
                let host = (f as usize) < self.m.imports.len();
                if op == 0x10 || host {
                    self.call(ty, if host { own::CALL_HOST } else { own::CALL }, f, 0)?;
                } else {
                    let words = self.m.types[ty as usize].param_words();
                    let a = self.args(self.m.types[ty as usize].params.len())?;
                    self.op(own::TAIL, f, a, words);
                }
                if op == 0x12 {
                    if host {
                        self.ret()?;
                    }
                    self.dead = true;
                }
            }
            0x11 => {
                let ty = self.r.u()?;
                self.r.u()?;
                let ty = *self.m.type_of.get(ty as usize).ok_or("no such type")?;
                let i = self.pop()?;
                let mut s = self.slot(i);
                // The arguments' places come before its own.
                if s != i.home {
                    self.copy(i.home, i);
                    s = i.home;
                    self.words = self.words.max(s + 1);
                }
                self.call(ty, own::CALL_INDIRECT, ty, s)?;
            }
            0x1a => {
                self.pop()?;
            }
            0x1b => self.select()?,
            0x1c => {
                for _ in 0..self.r.u()? {
                    self.r.byte()?;
                }
                self.select()?;
            }
            0x20 => {
                let i = self.r.u()?;
                let (s, ty) = *self.locals.get(i as usize).ok_or("no such local")?;
                self.push(Src::Slot(s), ty, false);
            }
            0x21 | 0x22 => {
                let i = self.r.u()?;
                self.set_local(i, op == 0x22)?;
            }
            0x23 => {
                let i = self.r.u()?;
                let ty = self.m.globals.get(i as usize).ok_or("no such global")?.0;
                self.def(own::GLOBAL_GET, ty, i, 0);
                self.stack.last_mut().expect("just pushed").clean = false;
            }
            0x24 => {
                let i = self.r.u()?;
                self.m.globals.get(i as usize).ok_or("no such global")?;
                let e = self.pop()?;
                let s = self.slot(e);
                self.op(own::GLOBAL_SET, i, s, 0);
            }
            0x28 | 0x2c..=0x2f => self.load(op.into(), I32)?,
            0x29 | 0x30..=0x35 => self.load(op.into(), I64)?,
            0x2a => self.load(op.into(), F32)?,
            0x2b => self.load(op.into(), F64)?,
            0x36..=0x3e => self.store(op.into())?,
            0x3f => {
                self.r.byte()?;
                self.def(op.into(), I32, 0, 0);
            }
            0x40 => {
                self.r.byte()?;
                self.unary(op.into(), I32)?;
            }
            0x41 => {
                let v = self.r.s()? as u32;
                self.push(Src::Const(v.into()), I32, true);
            }
            0x42 => {
                let v = self.r.s()? as u64;
                self.push(Src::Const(v), I64, v >> 32 == 0);
            }
            0x43 => {
                let v = u32::from_le_bytes(self.r.bytes()?);
                self.push(Src::Const(v.into()), F32, true);
            }
            0x44 => {
                let v = u64::from_le_bytes(self.r.bytes()?);
                self.push(Src::Const(v), F64, false);
            }
            0x45 => self.zero_test(0x46, I32)?,
            0x50 => self.zero_test(0x51, I64)?,
            0x46..=0x4f | 0x51..=0x66 => self.binary(op, I32)?,
            0x67..=0x69 => self.unary(op.into(), I32)?,
            0x6a..=0x78 => self.binary(op, I32)?,
            0x79..=0x7b => self.unary(op.into(), I64)?,
            0x7c..=0x8a => self.binary(op, I64)?,
            0x8b..=0x91 => self.unary(op.into(), F32)?,
            0x92..=0x98 => self.binary(op, F32)?,
            0x99..=0x9f => self.unary(op.into(), F64)?,
            0xa0..=0xa6 => self.binary(op, F64)?,
            // i32.wrap_i64: who reads an `i32` looks at its lower half.
            0xa7 => {
                let e = self.pop()?;
                let src = if let Src::Const(v) = e.src { Src::Const(v & 0xffff_ffff) } else { e.src };
                self.again(e, src, I32, e.clean);
            }
            0xa8..=0xab => self.unary(op.into(), I32)?,
            // i64.extend_i32_u
            0xad => {
                let e = self.pop()?;
                match e.src {
                    Src::Const(v) => self.again(e, Src::Const(v & 0xffff_ffff), I64, true),
                    _ if e.clean => self.again(e, e.src, I64, true),
                    Src::Slot(s) => self.def(op.into(), I64, s, 0),
                }
            }
            0xac | 0xae..=0xb1 => self.unary(op.into(), I64)?,
            0xb2..=0xb6 => self.unary(op.into(), F32)?,
            0xb7..=0xbb => self.unary(op.into(), F64)?,
            0xbc..=0xbf => {
                let e = self.pop()?;
                // A 32-bit float's word has a clean upper half.
                if op == 0xbe && !e.clean {
                    let s = self.slot(e);
                    self.def(0xad, F32, s, 0);
                } else {
                    let clean = op == 0xbc || e.clean;
                    self.again(e, e.src, [I32, I64, F32, F64][usize::from(op - 0xbc)], clean);
                }
            }
            0xc0 | 0xc1 => self.unary(op.into(), I32)?,
            0xc2..=0xc4 => self.unary(op.into(), I64)?,
            0xfc => self.bulk()?,
            0xfd => self.simd()?,
            _ => return Err(format!("instruction {op:#x}")),
        }
        Ok(())
    }

    /// Popped `e` again, as `src` of type `ty`.
    fn again(&mut self, e: Entry, src: Src, ty: Ty, clean: bool) {
        let last = self.last;
        self.push(src, ty, clean);
        debug_assert_eq!(self.stack.last().map(|n| n.home), Some(e.home));
        self.last = last;
    }

    fn bulk(&mut self) -> Result<(), String> {
        let sub = self.r.u()?;
        match sub {
            0..=3 => self.unary(FC | sub as u16, Ty::I32),
            4..=7 => self.unary(FC | sub as u16, Ty::I64),
            // memory.copy, memory.fill: the places of all three.
            10 | 11 => {
                self.r.byte()?;
                if sub == 10 {
                    self.r.byte()?;
                }
                let (n, b, a) = (self.pop()?, self.pop()?, self.pop()?);
                let (a, b, n) = (self.slot(a), self.slot(b), self.slot(n));
                self.op(FC | sub as u16, n, a, b);
                Ok(())
            }
            _ => Err(format!("instruction 0xfc {sub:#x}")),
        }
    }

    fn simd(&mut self) -> Result<(), String> {
        use Ty::{F64, I32, I64, V128};
        let sub = self.r.u()?;
        let code = SIMD | sub as u16;
        match sub {
            0x00 | 0x5d => self.load(code, V128)?,
            0x0b => self.store(code)?,
            0x0c => {
                let (a, b) = (u64::from_le_bytes(self.r.bytes()?), u64::from_le_bytes(self.r.bytes()?));
                let home = self.top();
                self.constant(home, a);
                self.constant(home + 1, b);
                self.push(Src::Slot(home), V128, false);
            }
            0x12 | 0x14 => self.unary(code, V128)?,
            0x1d | 0x21 => {
                let lane = self.r.byte()?;
                let v = self.pop()?;
                let s = self.slot(v);
                let ty = if sub == 0x1d { I64 } else { F64 };
                self.def(code, ty, s, lane.into());
                self.stack.last_mut().expect("just pushed").clean = false;
            }
            0x1e | 0x22 => {
                let lane = self.r.byte()?;
                let (x, v) = (self.pop()?, self.pop()?);
                let (v, x) = (self.slot(v), self.slot(x));
                self.three(code, V128, v, x, lane.into());
            }
            0x53 | 0xc3 | 0xc4 => self.unary(code, I32)?,
            0x4d | 0x5e | 0x5f | 0xc0 | 0xc1 | 0xec | 0xed | 0xef => self.unary(code, V128)?,
            0x47..=0x4c | 0x4e..=0x51 | 0xcb..=0xce | 0xd1 | 0xd5..=0xdb | 0xf0..=0xf7 => {
                let (b, a) = (self.pop()?, self.pop()?);
                let (a, b) = (self.slot(a), self.slot(b));
                self.def(code, V128, a, b);
            }
            0x52 => {
                let (c, b, a) = (self.pop()?, self.pop()?, self.pop()?);
                let (a, b, c) = (self.slot(a), self.slot(b), self.slot(c));
                self.three(code, V128, a, b, c);
            }
            0x5b => {
                let (_, offset) = (self.r.u()?, self.r.u()?);
                let lane = self.r.byte()?;
                let (v, a) = (self.pop()?, self.pop()?);
                let (a, v) = (self.slot(a), self.slot(v));
                // One lane of it, as an `i64.store`.
                self.op(0x37, v + u32::from(lane & 1), a, offset);
            }
            _ => return Err(format!("instruction 0xfd {sub:#x}")),
        }
        Ok(())
    }
}

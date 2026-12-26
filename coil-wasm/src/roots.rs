//! Where the tracing collector finds what a wasm function's locals name.
//!
//! wasm has no stack to scan: a local, and a word on a function's operand
//! stack, are out of the module's reach. So in a program that traces, on
//! the runtime written in Coil ([`crate::coil_rt`]), a function whose calls
//! may collect has a frame on the shadow stack, which is memory, with a slot
//! for each value an object may be in and that a collection may come upon:
//! one live across such an op, or an operand of it. Each op that sets a
//! value with a slot stores it there too, so whenever a collection runs,
//! every frame above it holds what its function goes on to use. The
//! collector reads the shadow stack word by word, as it reads a native one
//! (`coil_rt::tr_stack`), the words of calls and the homes of `defer`s
//! among them. A frame that parks has its words in its park record, a block
//! of the runtime's, which the collector reads too.

use std::collections::HashSet;

use compiler::native_mir::{MirCastKind, MirFunc, MirInst, MirTy, Terminator, ValueId};

use crate::cfg::{self, Cfg};

/// The slots of one function's frame.
pub struct Slots {
    /// Each value's byte offset, or `u32::MAX`.
    at: Vec<u32>,
    bytes: u32,
}

impl Slots {
    /// The frame of program body `f`.
    pub fn of(f: &MirFunc, pos_of: &[usize], cfg: &Cfg) -> Slots {
        let object = |v: ValueId| !matches!(f.types[v.index()], MirTy::F64 | MirTy::Bool);
        Slots::new(f, pos_of, &objects(f, object), Some(cfg), collects)
    }

    /// The frame of runtime body `f`, whose words have no types: `collects`
    /// says which of its ops may collect. `None` when none does.
    #[cfg(not(target_family = "wasm"))]
    pub fn of_runtime(f: &MirFunc, pos_of: &[usize], collects: impl Fn(&MirInst) -> bool) -> Option<Slots> {
        if !f.blocks.iter().flat_map(|b| &b.insts).any(&collects) {
            return None;
        }
        let mut s = Slots::new(f, pos_of, &objects(f, |_| true), None, collects);
        // An object whose words' address alone the body goes on with is
        // most often a parameter.
        for p in &f.params {
            s.add(p.index());
        }
        Some(s)
    }

    fn new(f: &MirFunc, pos_of: &[usize], object: &[bool], polls: Option<&Cfg>, collects: impl Fn(&MirInst) -> bool) -> Slots {
        let mut s = Slots { at: vec![u32::MAX; f.types.len()], bytes: 0 };
        let live_in = live_in(f, pos_of);
        for (x, b) in f.blocks.iter().enumerate() {
            let mut live = live_out(f, pos_of, &live_in, x);
            let mut need = |vs: &Bits| vs.each(|v| {
                if object[v] {
                    s.add(v);
                }
            });
            // A program body polls at a loop's back edge (what the edge's
            // φs take is what lives there) and as it returns.
            if let Some(cfg) = polls {
                let back = cfg::successors(f, pos_of, x).iter().any(|&t| cfg.rpo[t] <= cfg.rpo[x]);
                if back || matches!(b.term, Some(Terminator::Return { .. } | Terminator::JumpIfMatch { .. })) {
                    let mut at_end = live.clone();
                    for &t in &cfg::successors(f, pos_of, x) {
                        for i in &f.blocks[t].insts {
                            if let MirInst::Phi { dest, .. } = i {
                                at_end.set(dest.index());
                            }
                        }
                    }
                    b.term.iter().flat_map(|t| t.uses()).for_each(|v| at_end.set(v.index()));
                    need(&at_end);
                }
            }
            b.term.iter().flat_map(|t| t.uses()).for_each(|v| live.set(v.index()));
            // The poll an op that may release owes comes after the count
            // bookkeeping that follows it, or at the block's end.
            let owes = |k: usize| polls.is_some() && b.insts[..k].iter().rev().take_while(|i| i.defers_release_poll() || i.may_release()).any(MirInst::may_release);
            if owes(b.insts.len()) {
                need(&live);
            }
            for (k, i) in b.insts.iter().enumerate().rev() {
                let asks = collects(i);
                if asks {
                    need(&live);
                }
                i.dests().for_each(|d| live.clear(d.index()));
                if !matches!(i, MirInst::Phi { .. }) {
                    i.operands().iter().for_each(|v| live.set(v.index()));
                }
                if asks || owes(k) {
                    need(&live);
                }
            }
        }
        s
    }

    fn add(&mut self, v: usize) {
        if self.at[v] == u32::MAX {
            self.at[v] = self.bytes;
            self.bytes += 8;
        }
    }

    /// The offset of `v`'s slot, if it has one.
    pub fn at(&self, v: ValueId) -> Option<u32> {
        self.at.get(v.index()).copied().filter(|&at| at != u32::MAX)
    }

    /// The frame's size, which keeps the shadow stack's alignment.
    pub fn bytes(&self) -> u32 {
        self.bytes.next_multiple_of(16)
    }
}

/// Whether op `i` of a program body may collect: all but the ones that
/// call nothing.
fn collects(i: &MirInst) -> bool {
    !matches!(
        i,
        MirInst::Const { .. }
            | MirInst::Bin { .. }
            | MirInst::Cmp { .. }
            | MirInst::Select { .. }
            | MirInst::Unary { .. }
            | MirInst::Cast { .. }
            | MirInst::Phi { .. }
            | MirInst::KeepAlive { .. }
            | MirInst::ClearWord { .. }
            | MirInst::LoadStatic { .. }
            | MirInst::StoreStatic { .. }
            | MirInst::HomeLoad { .. }
            | MirInst::HomeStore { .. }
            | MirInst::CodePtr { .. }
            | MirInst::String { .. }
            | MirInst::ArrayLen { .. }
    )
}

/// Which values of `f` may be an object's word (or point into one), by
/// index: every one `typed` admits but a constant and what is computed from
/// such alone.
fn objects(f: &MirFunc, typed: impl Fn(ValueId) -> bool) -> Vec<bool> {
    let mut out = vec![false; f.types.len()];
    for p in &f.params {
        out[p.index()] = typed(*p);
    }
    for b in &f.blocks {
        if let Some(Terminator::JumpIfMatch { payloads, .. }) = &b.term {
            for p in payloads {
                out[p.index()] = typed(*p);
            }
        }
    }
    loop {
        let mut changed = false;
        for i in f.blocks.iter().flat_map(|b| &b.insts) {
            let may = match i {
                MirInst::Const { .. } | MirInst::Cmp { .. } | MirInst::ArrayLen { .. } | MirInst::CodePtr { .. } => false,
                MirInst::Cast { kind: MirCastKind::Word, .. } | MirInst::Phi { .. } | MirInst::Bin { .. } | MirInst::Select { .. } | MirInst::Unary { .. } => i.operands().iter().any(|v| out[v.index()]),
                MirInst::Cast { .. } => false,
                _ => true,
            };
            if may {
                for d in i.dests() {
                    if !out[d.index()] && typed(d) {
                        out[d.index()] = true;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            return out;
        }
    }
}

/// A set of values.
#[derive(Clone, PartialEq)]
struct Bits(Vec<u64>);

impl Bits {
    fn new(n: usize) -> Bits {
        Bits(vec![0; n.div_ceil(64)])
    }

    fn set(&mut self, v: usize) {
        self.0[v / 64] |= 1 << (v % 64);
    }

    fn clear(&mut self, v: usize) {
        self.0[v / 64] &= !(1 << (v % 64));
    }

    fn join(&mut self, other: &Bits) {
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a |= b;
        }
    }

    fn each(&self, mut f: impl FnMut(usize)) {
        for (k, &w) in self.0.iter().enumerate() {
            let mut w = w;
            while w != 0 {
                f(64 * k + w.trailing_zeros() as usize);
                w &= w - 1;
            }
        }
    }
}

/// A local for each value of runtime body `f`, by index, and how many there
/// are: values that never live at once share one, so a frame of the body
/// takes no more of the host's stack than it needs. Each op reads its
/// operands before it sets its result, so the two may share. In the
/// dominator tree's order each value takes the first local none that lives
/// there has.
#[cfg(not(target_family = "wasm"))]
pub fn share_locals(f: &MirFunc, pos_of: &[usize], cfg: &Cfg) -> (Vec<u32>, u32) {
    fn take(at: &mut [u32], count: &mut u32, live: &Bits, v: usize) {
        let mut taken = vec![false; *count as usize];
        live.each(|o| {
            if o != v && let Some(t) = taken.get_mut(at[o] as usize) {
                *t = true;
            }
        });
        at[v] = taken.iter().position(|t| !t).map_or(*count, |c| c as u32);
        *count = (*count).max(at[v] + 1);
    }
    let live_in = live_in(f, pos_of);
    let mut at = vec![u32::MAX; f.types.len()];
    let mut count = 0;
    let mut work = vec![pos_of[f.entry.0 as usize]];
    while let Some(x) = work.pop() {
        let insts = &f.blocks[x].insts;
        // Every edge in sets all the φs, the unused ones too.
        let mut start = live_in[x].clone();
        for i in insts.iter().filter(|i| matches!(i, MirInst::Phi { .. })) {
            i.dests().for_each(|d| {
                take(&mut at, &mut count, &start, d.index());
                start.set(d.index());
            });
        }
        let mut live = live_out(f, pos_of, &live_in, x);
        f.blocks[x].term.iter().flat_map(|t| t.uses()).for_each(|v| live.set(v.index()));
        let mut after = Vec::with_capacity(insts.len());
        for i in insts.iter().rev() {
            after.push(live.clone());
            i.dests().for_each(|d| live.clear(d.index()));
            if !matches!(i, MirInst::Phi { .. }) {
                i.operands().iter().for_each(|v| live.set(v.index()));
            }
        }
        for (i, live) in insts.iter().zip(after.iter().rev()).filter(|(i, _)| !matches!(i, MirInst::Phi { .. })) {
            i.dests().for_each(|d| take(&mut at, &mut count, live, d.index()));
        }
        work.extend(&cfg.children[x]);
    }
    (at, count)
}

/// What lives as block `x` ends: what its successors start with, a φ's
/// argument in place of the φ.
fn live_out(f: &MirFunc, pos_of: &[usize], live_in: &[Bits], x: usize) -> Bits {
    let mut out = Bits::new(f.types.len());
    let id = f.blocks[x].id;
    for t in cfg::successors(f, pos_of, x) {
        out.join(&live_in[t]);
        for i in &f.blocks[t].insts {
            if let MirInst::Phi { args, .. } = i {
                args.iter().filter(|(b, _)| *b == id).for_each(|(_, v)| out.set(v.index()));
            }
        }
    }
    out
}

/// What each block starts with, its φs not among it.
fn live_in(f: &MirFunc, pos_of: &[usize]) -> Vec<Bits> {
    let mut live = vec![Bits::new(f.types.len()); f.blocks.len()];
    let mut preds: Vec<HashSet<usize>> = vec![HashSet::new(); f.blocks.len()];
    for x in 0..f.blocks.len() {
        for t in cfg::successors(f, pos_of, x) {
            preds[t].insert(x);
        }
    }
    let mut work: Vec<usize> = (0..f.blocks.len()).collect();
    while let Some(x) = work.pop() {
        let b = &f.blocks[x];
        let mut now = live_out(f, pos_of, &live, x);
        b.term.iter().flat_map(|t| t.uses()).for_each(|v| now.set(v.index()));
        for i in b.insts.iter().rev() {
            i.dests().for_each(|d| now.clear(d.index()));
            if !matches!(i, MirInst::Phi { .. }) {
                i.operands().iter().for_each(|v| now.set(v.index()));
            }
        }
        if now != live[x] {
            live[x] = now;
            work.extend(&preds[x]);
        }
    }
    live
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::native_mir::{BlockId, MirBlock, MirConst};

    /// `f(o)`: `n = 1; a = host(); b = host(); return a`: `o` and `a` have a
    /// slot, the constant and the result nothing reads after do not.
    #[test]
    fn a_slot_for_what_lives_across_an_op_that_may_collect() {
        let host = |dest: u32, args: Vec<ValueId>| MirInst::HostInvoke { dest: ValueId(dest), dest_hi: None, native_id: 0, layout: 0, args };
        let mut f = MirFunc::new("t");
        f.types = vec![MirTy::HeapRef, MirTy::I64, MirTy::HeapRef, MirTy::I64, MirTy::I64];
        f.params = vec![ValueId(0)];
        let mut b = MirBlock::new(BlockId(0));
        b.insts = vec![
            MirInst::Const { dest: ValueId(1), c: MirConst::I64(1) },
            host(2, vec![ValueId(0)]),
            host(3, vec![ValueId(1)]),
            host(4, vec![]),
        ];
        b.term = Some(Terminator::Return { lo: Some(ValueId(2)), hi: None, more: Vec::new() });
        f.blocks = vec![b];
        f.entry = BlockId(0);
        let cfg = cfg::analyze(&f, &[0], &[]).unwrap();
        let s = Slots::of(&f, &[0], &cfg);
        let has: Vec<bool> = (0..5).map(|v| s.at(ValueId(v)).is_some()).collect();
        assert_eq!(has, [true, false, true, false, false]);
        assert_eq!(s.bytes(), 16);
    }

    /// `f(o)`: `a = 1; b = 2; c = a + b; d = 3; return c + d`: `c` takes the
    /// local of an operand it ends, `d` another than `c`'s.
    #[test]
    fn values_that_never_live_at_once_share_a_local() {
        use compiler::native_mir::MirBinOp;
        let k = |dest: u32| MirInst::Const { dest: ValueId(dest), c: MirConst::I64(1) };
        let add = |dest: u32, lhs: u32, rhs: u32| MirInst::Bin { dest: ValueId(dest), op: MirBinOp::BitOr, ty: MirTy::I64, lhs: ValueId(lhs), rhs: ValueId(rhs) };
        let mut f = MirFunc::new("t");
        f.types = vec![MirTy::I64; 6];
        f.params = vec![ValueId(0)];
        let mut b = MirBlock::new(BlockId(0));
        b.insts = vec![k(1), k(2), add(3, 1, 2), k(4), add(5, 3, 4)];
        b.term = Some(Terminator::Return { lo: Some(ValueId(5)), hi: None, more: Vec::new() });
        f.blocks = vec![b];
        f.entry = BlockId(0);
        let cfg = cfg::analyze(&f, &[0], &[]).unwrap();
        let (at, count) = share_locals(&f, &[0], &cfg);
        assert_eq!((&at[1..], count), (&[0, 1, 0, 1, 0][..], 2));
    }
}

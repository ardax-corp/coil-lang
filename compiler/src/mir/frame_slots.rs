//! Frame slots: the allocations native code may make in the frame of the
//! body that allocates them instead of the heap (escape plan step 6,
//! `docs/internals/auto-regions.md`).
//!
//! An `Alloc` qualifies when its object holds only words that own nothing
//! (numbers, string constants, unit variants), and every use of it, and of
//! every word it travels as (a φ, a cast, a barrier's token), is one that
//! reads it in place:
//!
//! - a field read, a payload read or a tag test;
//! - a store of a number or an immortal object into one of its fields,
//!   one native code makes in place (a number field, or a word whose type
//!   says whether it is an object);
//! - a count change, a frame word cleared or kept, the allocation's own
//!   early free;
//! - a store into an unwind home whose loads only count;
//! - an argument of a direct call whose parameter is only *borrowed* there
//!   ([`borrowed_params`]), other than a tail call.
//!
//! No word of it may be live where the allocation runs again, so a slot a
//! loop reuses holds one object at a time. A body with a `yield`, or one a
//! debugger reads, has none.
//!
//! The MIR stays as it is: an engine that keeps the object in the heap
//! (the interpreter, or native code when its inline allocation refuses)
//! runs the same counts. A frame object is born with the immortal count,
//! so those counts never touch it, and the runtime never sees it.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use super::func::MirFunc;
use super::inst::{BlockId, MirAllocKind, MirInst, Terminator, ValueId};
use super::MirTy;
use crate::bodies::Label;

/// The most words a frame object may have.
pub const MAX_WORDS: usize = 16;

/// Each use of each value of `f`: (block index, instruction index, or
/// `None` for the terminator).
type Uses = HashMap<ValueId, Vec<(usize, Option<usize>)>>;

fn uses_of(f: &MirFunc) -> Uses {
    let mut uses: Uses = HashMap::default();
    for (b, block) in f.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            for v in inst.operands() {
                uses.entry(v).or_default().push((b, Some(i)));
            }
        }
        if let Some(t) = &block.term {
            for v in t.uses() {
                uses.entry(v).or_default().push((b, None));
            }
        }
    }
    uses
}

fn defs_of(f: &MirFunc) -> HashMap<ValueId, &MirInst> {
    let mut defs = HashMap::default();
    for block in &f.blocks {
        for inst in &block.insts {
            for d in inst.dests() {
                defs.insert(d, inst);
            }
        }
    }
    defs
}

/// Whether word `v` owns nothing: a number, or an immortal object (a
/// program string, a unit variant). `scalar`: its static kind says number.
fn owns_nothing(f: &MirFunc, defs: &HashMap<ValueId, &MirInst>, v: ValueId, scalar: bool) -> bool {
    if scalar || matches!(f.types.get(v.index()), Some(MirTy::F64 | MirTy::Bool)) {
        return true;
    }
    match defs.get(&v) {
        Some(MirInst::Const { .. } | MirInst::String { .. }) => true,
        Some(MirInst::Alloc { kind: MirAllocKind::Enum { .. }, elems, .. }) => elems.is_empty(),
        _ => false,
    }
}

/// Whether every load of unwind home `home` (in `f` and its cleanup pad)
/// only changes a count.
fn home_counts_only(f: &MirFunc, home: u16) -> bool {
    let check = |g: &MirFunc| {
        let uses = uses_of(g);
        g.blocks.iter().flat_map(|b| &b.insts).all(|inst| match inst {
            MirInst::HomeLoad { dest, home: h } if *h == home => uses.get(dest).is_none_or(|us| {
                us.iter().all(|&(b, at)| {
                    at.is_some_and(|i| matches!(&g.blocks[b].insts[i], MirInst::RcInc { src, guard: None, .. } | MirInst::RcDec { src, guard: None, .. } if src == dest))
                })
            }),
            _ => true,
        })
    };
    check(f) && f.cleanup.as_deref().is_none_or(check)
}

/// Whether a body may hold frame objects, or borrow its parameters.
fn plain(f: &MirFunc) -> bool {
    !f.debug_keep && !f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, MirInst::Yield { .. }))
}

/// The words `root` travels as in `f` when every use of each reads it in
/// place (module docs); `None` when one does not. `alloc`: `root` is an
/// allocation of `f` (its early free is allowed), else a parameter.
/// `borrowed(target, i)`: the callee at `target` only borrows parameter
/// `i`. `tail`: whether a block of `f` ends in a tail call.
fn aliases(
    f: &MirFunc,
    uses: &Uses,
    defs: &HashMap<ValueId, &MirInst>,
    root: ValueId,
    alloc: bool,
    borrowed: &dyn Fn(Label, usize) -> bool,
    tail: &dyn Fn(BlockId) -> bool,
) -> Option<HashSet<ValueId>> {
    let mut seen = HashSet::from_iter([root]);
    let mut work = vec![root];
    while let Some(v) = work.pop() {
        for &(b, at) in uses.get(&v).map_or(&[][..], Vec::as_slice) {
            let Some(i) = at else {
                match f.blocks[b].term.as_ref() {
                    Some(Terminator::JumpIfMatch { scrutinee, .. }) if *scrutinee == v => continue,
                    _ => return None,
                }
            };
            let next = match &f.blocks[b].insts[i] {
                MirInst::ProductLoad { object, .. } if *object == v => None,
                MirInst::MatchPayload { scrutinee, .. } if *scrutinee == v => None,
                MirInst::HeapFieldStore { object, value, scalar, .. } if *object == v && *value != v => {
                    // Native code stores a number field, or a word whose type
                    // says whether it is an object, in place; any other word
                    // goes to the runtime.
                    let in_place = *scalar || matches!(f.types.get(value.index()), Some(MirTy::F64 | MirTy::Bool | MirTy::HeapRef | MirTy::NicheOpt | MirTy::NicheRes));
                    if !in_place || !owns_nothing(f, defs, *value, *scalar) {
                        return None;
                    }
                    None
                }
                MirInst::RcInc { src, .. } | MirInst::RcDec { src, .. } if *src == v => None,
                MirInst::KeepAlive { .. } | MirInst::ClearWord { .. } => None,
                MirInst::FreeEarly { value, .. } if alloc && *value == root && v == root => None,
                MirInst::GcBarrier { dest, object, .. } if *object == v => Some(*dest),
                MirInst::Cast { dest, to: MirTy::I64 | MirTy::HeapRef, .. } => Some(*dest),
                MirInst::Phi { dest, .. } => Some(*dest),
                MirInst::HomeStore { home, value, .. } if *value == v => {
                    if !home_counts_only(f, *home) {
                        return None;
                    }
                    None
                }
                MirInst::Call { target, args, .. } => {
                    if tail(f.blocks[b].id) {
                        return None;
                    }
                    if !args.iter().enumerate().all(|(k, a)| *a != v || borrowed(*target, k)) {
                        return None;
                    }
                    None
                }
                _ => return None,
            };
            if let Some(n) = next
                && seen.insert(n)
            {
                work.push(n);
            }
        }
    }
    Some(seen)
}

/// The parameters each body only borrows: bit `i` of `masks[k]` when body
/// `k` reads its parameter `i` in place and passes it on only where it is
/// borrowed again (module docs; a recursive call borrows). `funcs[k]` is
/// `None` for a body not compiled; `by_label` names a call's body.
#[must_use]
pub fn borrowed_params(funcs: &[Option<&MirFunc>], by_label: &dyn Fn(Label) -> Option<usize>) -> Vec<u64> {
    let mut masks: Vec<u64> = funcs
        .iter()
        .map(|f| match f {
            Some(f) if plain(f) => {
                let n = f.params.len().min(64);
                if n == 64 { u64::MAX } else { (1u64 << n) - 1 }
            }
            _ => 0,
        })
        .collect();
    let facts: Vec<Option<(Uses, HashMap<ValueId, &MirInst>)>> = funcs.iter().map(|f| f.map(|f| (uses_of(f), defs_of(f)))).collect();
    let none = |_: BlockId| false;
    loop {
        let mut changed = false;
        for (k, f) in funcs.iter().enumerate() {
            let (Some(f), Some((uses, defs))) = (f, &facts[k]) else {
                continue;
            };
            for (i, &p) in f.params.iter().enumerate().take(64) {
                if masks[k] & (1 << i) == 0 {
                    continue;
                }
                let borrowed = |t: Label, j: usize| j < 64 && by_label(t).is_some_and(|c| masks[c] & (1 << j) != 0);
                if aliases(f, uses, defs, p, false, &borrowed, &none).is_none() {
                    masks[k] &= !(1 << i);
                    changed = true;
                }
            }
        }
        if !changed {
            return masks;
        }
    }
}

/// The allocations of `f` native code may make in its frame (module
/// docs). `borrowed(target, i)`: the callee at `target` only borrows its
/// parameter `i` ([`borrowed_params`]); `tail`: whether a block of `f`
/// ends in a tail call.
#[must_use]
pub fn frame_allocs(f: &MirFunc, borrowed: &dyn Fn(Label, usize) -> bool, tail: &dyn Fn(BlockId) -> bool) -> HashSet<ValueId> {
    let mut out = HashSet::default();
    if !plain(f) {
        return out;
    }
    let uses = uses_of(f);
    let defs = defs_of(f);
    let mut live: Option<Liveness> = None;
    for (b, block) in f.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            let MirInst::Alloc { dest, kind, elems, kinds } = inst else {
                continue;
            };
            let kinds = u64::from(*kinds);
            let fits = match kind {
                MirAllocKind::Enum { .. } => !elems.is_empty() && elems.len() <= MAX_WORDS,
                MirAllocKind::Object { nfields, .. } => (*nfields as usize) <= MAX_WORDS && elems.len() <= MAX_WORDS,
                _ => false,
            };
            if !fits || f.region_allocs.contains(dest) {
                continue;
            }
            let words_ok = elems.iter().enumerate().all(|(k, &e)| {
                let word_kind = if k < 16 { ((kinds >> (2 * k)) & 3) as u8 } else { common::WORD_UNKNOWN };
                owns_nothing(f, &defs, e, matches!(word_kind, common::WORD_SCALAR | common::WORD_BYTE) && matches!(kind, MirAllocKind::Enum { .. }))
            });
            if !words_ok {
                continue;
            }
            let Some(set) = aliases(f, &uses, &defs, *dest, true, borrowed, tail) else {
                continue;
            };
            let live = live.get_or_insert_with(|| Liveness::new(f));
            if !live.any_live_before(f, b, i, &set) {
                out.insert(*dest);
            }
        }
    }
    out
}

/// Live values at block ends, for the values asked about.
struct Liveness {
    /// Values each block reads before it defines them, and those it
    /// defines (a φ's operands count as read at the end of their edge's
    /// block).
    gen_kill: Vec<(HashSet<ValueId>, HashSet<ValueId>)>,
    succs: Vec<Vec<usize>>,
    index: HashMap<BlockId, usize>,
    live_out: Vec<HashSet<ValueId>>,
    solved: bool,
}

impl Liveness {
    fn new(f: &MirFunc) -> Self {
        let index: HashMap<BlockId, usize> = f.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
        let n = f.blocks.len();
        let mut gen_kill = vec![(HashSet::default(), HashSet::default()); n];
        let mut succs = vec![Vec::new(); n];
        for (bi, block) in f.blocks.iter().enumerate() {
            if let Some(t) = &block.term {
                succs[bi] = t.successors().filter_map(|s| index.get(&s).copied()).collect();
            }
            let (gen_set, kill) = &mut gen_kill[bi];
            for inst in &block.insts {
                if let MirInst::Phi { .. } = inst {
                } else {
                    for v in inst.operands() {
                        if !kill.contains(&v) {
                            gen_set.insert(v);
                        }
                    }
                }
                for d in inst.dests() {
                    kill.insert(d);
                }
            }
            if let Some(t) = &block.term {
                for v in t.uses() {
                    if !kill.contains(&v) {
                        gen_set.insert(v);
                    }
                }
                for &d in t.binds() {
                    kill.insert(d);
                }
            }
        }
        // A φ's operand is read at the end of its edge's block.
        for block in &f.blocks {
            for inst in &block.insts {
                if let MirInst::Phi { args, .. } = inst {
                    for (pred, v) in args {
                        if let Some(&p) = index.get(pred)
                            && !gen_kill[p].1.contains(v)
                        {
                            gen_kill[p].0.insert(*v);
                        }
                    }
                }
            }
        }
        Self { gen_kill, succs, index, live_out: vec![HashSet::default(); n], solved: false }
    }

    fn solve(&mut self) {
        if self.solved {
            return;
        }
        self.solved = true;
        let n = self.succs.len();
        let mut live_in: Vec<HashSet<ValueId>> = self.gen_kill.iter().map(|(g, _)| g.clone()).collect();
        loop {
            let mut changed = false;
            for b in (0..n).rev() {
                let mut out = HashSet::default();
                for &s in &self.succs[b] {
                    out.extend(live_in[s].iter().copied());
                }
                let (gen_set, kill) = &self.gen_kill[b];
                let mut inn: HashSet<ValueId> = out.iter().filter(|v| !kill.contains(v)).copied().collect();
                inn.extend(gen_set.iter().copied());
                if out != self.live_out[b] {
                    self.live_out[b] = out;
                    changed = true;
                }
                if inn != live_in[b] {
                    live_in[b] = inn;
                    changed = true;
                }
            }
            if !changed {
                return;
            }
        }
    }

    /// Whether a value of `set` is live right before instruction `at` of
    /// block `b`.
    fn any_live_before(&mut self, f: &MirFunc, b: usize, at: usize, set: &HashSet<ValueId>) -> bool {
        self.solve();
        let block = &f.blocks[b];
        let mut live: HashSet<ValueId> = self.live_out[b].iter().filter(|v| set.contains(v)).copied().collect();
        // φ operands this block feeds are in `live_out` through `gen`
        // only when not defined here: add the ones defined here too.
        for &s in &self.succs[b] {
            for inst in &f.blocks[s].insts {
                if let MirInst::Phi { args, .. } = inst {
                    for (pred, v) in args {
                        if self.index.get(pred) == Some(&b) && set.contains(v) {
                            live.insert(*v);
                        }
                    }
                }
            }
        }
        if let Some(t) = &block.term {
            for &d in t.binds() {
                live.remove(&d);
            }
            live.extend(t.uses().filter(|v| set.contains(v)));
        }
        for inst in block.insts[at..].iter().rev() {
            for d in inst.dests() {
                live.remove(&d);
            }
            if !matches!(inst, MirInst::Phi { .. }) {
                live.extend(inst.operands().into_iter().filter(|v| set.contains(v)));
            }
        }
        !live.is_empty()
    }
}

#[cfg(test)]
#[path = "frame_slots.tests.rs"]
mod tests;

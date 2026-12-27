//! Compiled parking (`docs/internals/wasm.md`, "How a module is built"): a body
//! whose call may park (a yield, a task's wait, or a call that may reach
//! one) leaves its words in a park record and returns, and its resume
//! re-enters the function, which reloads them and goes straight to the op
//! it parked at. This is the emitter's own Asyncify, only where parks can
//! happen.
//!
//! The op a frame parks at must start a block, so [`plan`] splits the
//! body there; `emit.rs` adds the edges a resume takes to it (through the
//! header of every loop it is in, so the flow stays reducible) and the
//! code that saves and reloads the words.

use std::collections::HashMap;

use compiler::native_mir::{BlockId, Label, MirFunc, MirInst, Terminator};

use crate::emit::Callee;

/// Whether op `i` may park its frame: it yields, waits (a host native that
/// is not a leaf, which may suspend the task), resumes a generator (whose
/// wait parks its resumer), or calls a body that may (a function value's
/// is unknown).
pub fn parks_at(i: &MirInst, callees: &[Callee], by_label: &HashMap<Label, usize>) -> bool {
    match i {
        MirInst::HostInvoke { native_id, .. } => *native_id != common::UNWIND_RESUME_ID && !common::host_is_leaf(u64::from(*native_id)),
        MirInst::Yield { .. } | MirInst::ResumeCoro { .. } | MirInst::CallIndirect { .. } => true,
        MirInst::Call { target, .. } => by_label.get(target).is_none_or(|&ci| callees[ci].may_park),
        _ => false,
    }
}

/// [`Callee::may_park`] of every body: one left to the interpreter may,
/// and so may a compiled one with an op that [`parks_at`].
pub fn may_park(bodies: &[&MirFunc], callees: &mut [Callee], by_label: &HashMap<Label, usize>) {
    for c in callees.iter_mut() {
        c.may_park = c.func.is_none();
    }
    loop {
        let mut changed = false;
        for (i, f) in bodies.iter().enumerate() {
            if callees[i].may_park {
                continue;
            }
            if f.blocks.iter().flat_map(|b| &b.insts).any(|x| parks_at(x, callees, by_label)) {
                callees[i].may_park = true;
                changed = true;
            }
        }
        if !changed {
            return;
        }
    }
}

/// A body made ready to park: each op that may park starts a block.
pub struct Plan {
    pub f: MirFunc,
    /// Park site `j` (from 1) is the first op of block `sites[j - 1]`.
    pub sites: Vec<BlockId>,
}

/// The body `f` split at its park sites, or `None` when it has none.
pub fn plan(f: &MirFunc, callees: &[Callee], by_label: &HashMap<Label, usize>) -> Option<Plan> {
    plan_at(f, |x| parks_at(x, callees, by_label))
}

/// A generator's body split at its yields, the only ops that park on the
/// runtime written in Coil: a resume there is a call, which returns when
/// the generator yields.
pub fn plan_yields(f: &MirFunc) -> Option<Plan> {
    plan_at(f, |x| matches!(x, MirInst::Yield { .. }))
}

/// The body `f` split at the ops `parks_at` names.
fn plan_at(f: &MirFunc, parks_at: impl Fn(&MirInst) -> bool) -> Option<Plan> {
    if !f.blocks.iter().flat_map(|b| &b.insts).any(&parks_at) {
        return None;
    }
    let mut g = f.clone();
    let mut next = f.blocks.iter().map(|b| b.id.0).max().unwrap_or(0).max(f.entry.0) + 1;
    let mut blocks = Vec::with_capacity(f.blocks.len());
    let mut sites = Vec::new();
    // Each block that became more: its id, and its last part's.
    let mut renamed: HashMap<BlockId, BlockId> = HashMap::new();
    for b in std::mem::take(&mut g.blocks) {
        let ks: Vec<usize> = b.insts.iter().enumerate().filter(|(_, x)| parks_at(x)).map(|(k, _)| k).collect();
        if ks.is_empty() {
            blocks.push(b);
            continue;
        }
        let mut cuts: Vec<usize> = ks.iter().copied().filter(|&k| k > 0).collect();
        cuts.push(b.insts.len());
        let mut insts = b.insts;
        let term = b.term;
        let mut id = b.id;
        let mut start = 0;
        if ks[0] == 0 {
            sites.push(id);
        }
        for (n, &cut) in cuts.iter().enumerate() {
            let rest = insts.split_off(cut - start);
            let last = n + 1 == cuts.len();
            let mut part = compiler::native_mir::MirBlock::new(id);
            part.insts = std::mem::replace(&mut insts, rest);
            if last {
                part.term = term.clone();
            } else {
                let to = BlockId(next);
                next += 1;
                part.term = Some(Terminator::Jump { dest: to });
                sites.push(to);
                id = to;
            }
            start = cut;
            blocks.push(part);
        }
        if id != b.id {
            renamed.insert(b.id, id);
        }
    }
    // Successors name the last part as the edge's source.
    for b in &mut blocks {
        for i in &mut b.insts {
            if let MirInst::Phi { args, .. } = i {
                for (from, _) in args.iter_mut() {
                    if let Some(&to) = renamed.get(from) {
                        *from = to;
                    }
                }
            }
        }
    }
    for (from, to) in &renamed {
        if let Some(loc) = g.term_locs.remove(from) {
            g.term_locs.insert(*to, loc);
        }
    }
    g.blocks = blocks;
    Some(Plan { f: g, sites })
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::native_mir::{MirBlock, MirTy, ValueId};

    fn host(dest: u32) -> MirInst {
        // A native that is not a leaf: `sleep`'s kind.
        let id = (0..u16::MAX).find(|&i| !common::host_is_leaf(u64::from(i)) && i != common::UNWIND_RESUME_ID).unwrap();
        MirInst::HostInvoke { dest: ValueId(dest), dest_hi: None, native_id: id, layout: 0, args: Vec::new() }
    }

    fn konst(dest: u32) -> MirInst {
        MirInst::Const { dest: ValueId(dest), c: compiler::native_mir::MirConst::I64(1) }
    }

    #[test]
    fn each_park_site_starts_a_block_and_successors_follow_the_last_part() {
        let mut f = MirFunc::new("t");
        f.blocks.clear();
        f.types = vec![MirTy::I64; 6];
        let mut b0 = MirBlock::new(BlockId(0));
        b0.insts = vec![konst(0), host(1), konst(2), host(3)];
        b0.term = Some(Terminator::Jump { dest: BlockId(1) });
        let mut b1 = MirBlock::new(BlockId(1));
        b1.insts = vec![MirInst::Phi { dest: ValueId(4), ty: MirTy::I64, args: vec![(BlockId(0), ValueId(3))] }];
        b1.term = Some(Terminator::Return { lo: Some(ValueId(4)), hi: None, more: Vec::new() });
        f.blocks = vec![b0, b1];
        f.entry = BlockId(0);
        let p = plan(&f, &[], &HashMap::new()).unwrap();
        assert_eq!(p.f.blocks.len(), 4);
        assert_eq!(p.sites.len(), 2);
        for s in &p.sites {
            let b = p.f.blocks.iter().find(|b| b.id == *s).unwrap();
            assert!(matches!(b.insts[0], MirInst::HostInvoke { .. }));
        }
        let last = *p.sites.last().unwrap();
        let MirInst::Phi { args, .. } = &p.f.blocks.iter().find(|b| b.id == BlockId(1)).unwrap().insts[0] else { unreachable!() };
        assert_eq!(args[0].0, last);
    }
}

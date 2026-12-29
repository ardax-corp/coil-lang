//! Loop unswitching: a branch on a flag the loop does not change.
//!
//! ```text
//! while f < n {
//!     ...
//!     if live { rev[f] = rev[f] + m; }
//!     f += 1;
//! }
//! ```
//!
//! tests `live` on every trip although it is the same on all of them. The
//! loop is copied: the flag is tested once, in front, and picks a copy
//! that knows its value. In each copy the flag is a constant, so SCCP turns
//! the branch into a jump and drops the arm that never runs; the flag is no
//! longer read in the loop, and takes no register there (#3224).
//!
//! A loop qualifies when it has a preheader (one way in from outside, a
//! jump to the header) and a branch in it tests a `bool` defined outside
//! it (a parameter, or a value from before the loop). A block the loop
//! exits to takes the copy's values on the copy's edges, and a read after
//! the loop of a value it defines reads a φ of the value and its copy
//! where the paths from the two copies meet. A copy doubles the loop, so
//! a loop is unswitched only while it is small and the body has grown by
//! less than twice its own size, and SCCP runs after each copy so the
//! next one copies what is left.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use super::func::{MirBlock, MirFunc};
use super::inst::{BlockId, MirConst, MirInst, Terminator, ValueId};
use super::licm::{natural_loops, Dominators, LoopInfo};
use super::ty::MirTy;

/// The most ops a loop may hold to be copied.
const MAX_LOOP_OPS: usize = 320;
/// The most loops one body unswitches.
const MAX_UNSWITCHES: usize = 8;
/// What a body may grow by, as a multiple of its own size.
const GROWTH: usize = 2;
/// What a small body may grow by, in ops.
const MIN_GROWTH: usize = 256;

/// Unswitch every loop that qualifies, within the budget; how many.
pub fn unswitch_loops(func: &mut MirFunc) -> usize {
    if func.debug_keep || func.keep_lines {
        return 0;
    }
    let size = |func: &MirFunc| func.blocks.iter().map(|b| b.insts.len() + 1).sum::<usize>();
    let start = size(func);
    let budget = (start * GROWTH).max(MIN_GROWTH);
    let mut done = 0;
    while done < MAX_UNSWITCHES {
        let Some(plan) = find(func, start + budget - size(func).min(start + budget)) else {
            break;
        };
        apply(func, &plan);
        done += 1;
        // Each copy's branch on its constant becomes a jump and the arm
        // it never takes goes: the next copy copies only what is left.
        super::sccp(func);
    }
    done
}

/// A loop to copy on `flag`.
struct Plan {
    header: BlockId,
    blocks: Vec<BlockId>,
    pre: BlockId,
    flag: ValueId,
}

fn find(func: &MirFunc, room: usize) -> Option<Plan> {
    let mut loops = natural_loops(func);
    // Inner loops first: copying one copies less.
    loops.sort_by_key(|l| l.blocks.len());
    let preds = func.preds();
    loops.iter().find_map(|lp| {
        let ops: usize = lp.blocks.iter().map(|b| func.block(*b).insts.len() + 1).sum();
        if ops > MAX_LOOP_OPS || ops > room {
            return None;
        }
        plan_loop(func, lp, &preds)
    })
}

fn plan_loop(func: &MirFunc, lp: &LoopInfo, preds: &[Vec<BlockId>]) -> Option<Plan> {
    let h = lp.header;
    let inside = |b: &BlockId| lp.blocks.contains(b);
    // One way in from outside: a jump to the header.
    let outside_preds: Vec<BlockId> = preds[h.index()].iter().copied().filter(|p| !inside(p)).collect();
    let [pre] = outside_preds.as_slice() else { return None };
    if !matches!(func.block(*pre).term, Some(Terminator::Jump { dest }) if dest == h) {
        return None;
    }
    let mut blocks: Vec<BlockId> = lp.blocks.iter().copied().collect();
    blocks.sort();
    let defined: HashSet<ValueId> = blocks.iter().flat_map(|&b| func.block(b).insts.iter().flat_map(|i| i.dests())).collect();
    // The flag: a `bool` from outside that a branch in the loop tests.
    let flag = blocks.iter().find_map(|&b| match func.block(b).term {
        Some(Terminator::Br { cond, taken, not_taken }) if taken != not_taken && !defined.contains(&cond) && func.ty(cond) == MirTy::Bool => Some(cond),
        _ => None,
    })?;
    Some(Plan { header: h, blocks, pre: *pre, flag })
}

fn apply(func: &mut MirFunc, plan: &Plan) {
    let header = plan.header;
    let in_loop: HashSet<BlockId> = plan.blocks.iter().copied().collect();
    let defined: HashSet<ValueId> = plan.blocks.iter().flat_map(|&b| func.block(b).insts.iter().flat_map(|i| i.dests())).collect();
    // Blocks only the loop leads to: they may read what it defines.
    let doms = Dominators::new(func, &func.preds());
    let after: HashSet<BlockId> = func.blocks.iter().map(|b| b.id).filter(|&b| !in_loop.contains(&b) && doms.dominates(header, b)).collect();
    let (bmap, vmap) = clone_region(func, &plan.blocks);
    let map = |v: ValueId| vmap.get(&v).copied().unwrap_or(v);
    // The flag picks the copy: the loop as it was when set, the copy
    // otherwise; in each, a constant.
    let on = new_value(func, MirTy::Bool);
    let off = new_value(func, MirTy::Bool);
    // Each copy gets a preheader of its own, a plain jump to its header,
    // so it can be unswitched again on another flag.
    let mut ways_in = [BlockId(0); 2];
    for (k, h) in [header, bmap[&header]].into_iter().enumerate() {
        let id = BlockId(func.blocks.len() as u32);
        let mut blk = MirBlock::new(id);
        blk.term = Some(Terminator::Jump { dest: h });
        func.blocks.push(blk);
        for inst in &mut func.block_mut(h).insts {
            if let MirInst::Phi { args, .. } = inst {
                for (from, _) in args.iter_mut() {
                    if *from == plan.pre {
                        *from = id;
                    }
                }
            }
        }
        ways_in[k] = id;
    }
    if let Some(&loc) = func.term_locs.get(&plan.pre) {
        func.term_locs.insert(ways_in[0], loc);
        func.term_locs.insert(ways_in[1], loc);
    }
    let pre = func.block_mut(plan.pre);
    pre.insts.push(MirInst::Const { dest: on, c: MirConst::Bool(true) });
    pre.insts.push(MirInst::Const { dest: off, c: MirConst::Bool(false) });
    pre.term = Some(Terminator::Br { cond: plan.flag, taken: ways_in[0], not_taken: ways_in[1] });
    for (&b, k) in plan.blocks.iter().map(|b| (b, on)).chain(plan.blocks.iter().map(|b| (&bmap[b], off))) {
        let swap = |v: ValueId| if v == plan.flag { k } else { v };
        let blk = func.block_mut(b);
        for inst in &mut blk.insts {
            inst.rewrite_values(swap);
        }
        if let Some(t) = &mut blk.term {
            t.rewrite_values(swap);
        }
    }
    // A block the loop exits to takes, on each edge from the copy, what
    // it took on the matching edge from the loop.
    let copies: HashSet<BlockId> = bmap.values().copied().collect();
    let outside = |b: BlockId| !in_loop.contains(&b) && !copies.contains(&b);
    for bi in 0..func.blocks.len() {
        if !outside(func.blocks[bi].id) {
            continue;
        }
        for inst in &mut func.blocks[bi].insts {
            if let MirInst::Phi { args, .. } = inst {
                let extra: Vec<(BlockId, ValueId)> = args.iter().filter(|(p, _)| in_loop.contains(p)).map(|&(p, v)| (bmap[&p], map(v))).collect();
                args.extend(extra);
            }
        }
    }
    // A read after the loop of a value it defines reads, where the paths
    // from the two copies meet, a φ of the value and its copy.
    let mut ssa = Repair { preds: func.preds(), in_loop: &in_loop, copies: &copies, vmap: &vmap, memo: HashMap::default(), walking: HashSet::default(), pending: HashMap::default() };
    for bi in 0..func.blocks.len() {
        let id = func.blocks[bi].id;
        if !outside(id) {
            continue;
        }
        let mut insts = std::mem::take(&mut func.blocks[bi].insts);
        for inst in &mut insts {
            match inst {
                MirInst::Phi { args, .. } => {
                    for (p, v) in args.iter_mut() {
                        if defined.contains(v) && outside(*p) {
                            *v = ssa.at_end(func, *v, *p);
                        }
                    }
                }
                _ => {
                    let reads: Vec<ValueId> = inst.operands().into_iter().filter(|v| defined.contains(v)).collect();
                    if !reads.is_empty() {
                        let to: HashMap<ValueId, ValueId> = reads.into_iter().map(|v| (v, ssa.at_start(func, v, id))).collect();
                        inst.rewrite_values(|v| to.get(&v).copied().unwrap_or(v));
                    }
                }
            }
        }
        func.blocks[bi].insts = insts;
        let reads: Vec<ValueId> = func.blocks[bi].term.as_ref().map(|t| t.uses().filter(|v| defined.contains(v)).collect()).unwrap_or_default();
        if !reads.is_empty() {
            let to: HashMap<ValueId, ValueId> = reads.into_iter().map(|v| (v, ssa.at_start(func, v, id))).collect();
            if let Some(t) = &mut func.blocks[bi].term {
                t.rewrite_values(|v| to.get(&v).copied().unwrap_or(v));
            }
        }
    }
    for (b, phis) in std::mem::take(&mut ssa.pending) {
        let insts = &mut func.block_mut(b).insts;
        let rest = std::mem::take(insts);
        *insts = phis;
        insts.extend(rest);
    }
    // Lay out the loop's way in just ahead of it, and the copy with its
    // way in right after it: a value is still defined in a block laid out
    // ahead of those that read it. A block the loop exits to may lie among
    // the loop's own (a `break` arm); it reads the copy's values too, so it
    // goes after the copy.
    let last = func.blocks.iter().rposition(|b| in_loop.contains(&b.id)).expect("the loop has blocks");
    let added: HashSet<BlockId> = copies.iter().copied().chain(ways_in).collect();
    let mut order: Vec<BlockId> = Vec::with_capacity(func.blocks.len());
    let mut late = Vec::new();
    for (i, blk) in func.blocks.iter().enumerate() {
        if added.contains(&blk.id) {
            continue;
        }
        if blk.id == header {
            order.push(ways_in[0]);
        }
        if i < last && after.contains(&blk.id) {
            late.push(blk.id);
            continue;
        }
        order.push(blk.id);
        if i == last {
            order.push(ways_in[1]);
            order.extend(plan.blocks.iter().map(|b| bmap[b]));
            order.append(&mut late);
        }
    }
    func.relayout(&order);
}

/// Finds which copy of a loop value reaches a point after the loop.
struct Repair<'a> {
    preds: Vec<Vec<BlockId>>,
    in_loop: &'a HashSet<BlockId>,
    copies: &'a HashSet<BlockId>,
    vmap: &'a HashMap<ValueId, ValueId>,
    memo: HashMap<(ValueId, BlockId), ValueId>,
    walking: HashSet<(ValueId, BlockId)>,
    /// φs to put at the start of a block once the walk is done.
    pending: HashMap<BlockId, Vec<MirInst>>,
}

impl Repair<'_> {
    /// The copy of loop value `v` live at the end of `b`.
    fn at_end(&mut self, func: &mut MirFunc, v: ValueId, b: BlockId) -> ValueId {
        if self.in_loop.contains(&b) {
            return v;
        }
        if self.copies.contains(&b) {
            return self.vmap[&v];
        }
        self.at_start(func, v, b)
    }

    /// The copy of loop value `v` live at the start of `b`.
    fn at_start(&mut self, func: &mut MirFunc, v: ValueId, b: BlockId) -> ValueId {
        if let Some(&r) = self.memo.get(&(v, b)) {
            return r;
        }
        let mut preds = self.preds[b.index()].clone();
        preds.sort();
        preds.dedup();
        match preds.as_slice() {
            // Unreachable: nothing reads it.
            [] => v,
            [p] => {
                // Back here before the walk from here is done: `b` is on a
                // cycle, and its value is a φ of what reaches it from `p`.
                if !self.walking.insert((v, b)) {
                    let d = new_value(func, func.ty(v));
                    self.memo.insert((v, b), d);
                    return d;
                }
                let r = self.at_end(func, v, *p);
                self.walking.remove(&(v, b));
                if let Some(&d) = self.memo.get(&(v, b)) {
                    let ty = func.ty(v);
                    self.pending.entry(b).or_default().push(MirInst::Phi { dest: d, ty, args: vec![(*p, r)] });
                    return d;
                }
                self.memo.insert((v, b), r);
                r
            }
            _ => {
                let ty = func.ty(v);
                let dest = new_value(func, ty);
                self.memo.insert((v, b), dest);
                let args: Vec<(BlockId, ValueId)> = preds.iter().map(|&p| (p, self.at_end(func, v, p))).collect();
                self.pending.entry(b).or_default().push(MirInst::Phi { dest, ty, args });
                dest
            }
        }
    }
}

fn new_value(func: &mut MirFunc, ty: MirTy) -> ValueId {
    func.types.push(ty);
    ValueId(func.types.len() as u32 - 1)
}

/// Clone `blocks` with fresh blocks and values; edges between them go to
/// the clones, edges in from outside keep their sources, and what the body
/// records about a value (its locs, the sets it is in, the local it binds)
/// holds for its clone too. Returns the old → new block and value maps.
pub(super) fn clone_region(func: &mut MirFunc, blocks: &[BlockId]) -> (HashMap<BlockId, BlockId>, HashMap<ValueId, ValueId>) {
    let mut bmap = HashMap::default();
    for &b in blocks {
        let id = BlockId(func.blocks.len() as u32);
        func.blocks.push(MirBlock::new(id));
        bmap.insert(b, id);
    }
    let mut vmap: HashMap<ValueId, ValueId> = HashMap::default();
    for &b in blocks {
        for inst in &func.block(b).insts.clone() {
            for d in inst.dests() {
                let n = new_value(func, func.ty(d));
                vmap.insert(d, n);
                if let Some(&loc) = func.value_locs.get(&d) {
                    func.value_locs.insert(n, loc);
                }
                if let Some(&loc) = func.op_locs.get(&d) {
                    func.op_locs.insert(n, loc);
                }
            }
        }
    }
    for set in [
        &mut func.pure_calls,
        &mut func.invariant_loads,
        &mut func.byte_loads,
        &mut func.prefetch_loads,
        &mut func.region_allocs,
        &mut func.steady_calls,
        &mut func.bound_words,
        &mut func.scalar_words,
        &mut func.string_words,
    ] {
        let extra: Vec<ValueId> = set.iter().filter_map(|v| vmap.get(v).copied()).collect();
        set.extend(extra);
    }
    let binds: Vec<_> = func.local_binds.iter().filter_map(|&(l, v)| vmap.get(&v).map(|&n| (l, n))).collect();
    func.local_binds.extend(binds);
    let map = |v: ValueId| vmap.get(&v).copied().unwrap_or(v);
    for &b in blocks {
        let mut insts = func.block(b).insts.clone();
        for inst in &mut insts {
            inst.rewrite_dests(map);
            inst.rewrite_values(map);
            if let MirInst::Phi { args, .. } = inst {
                for (from, _) in args.iter_mut() {
                    if let Some(&n) = bmap.get(from) {
                        *from = n;
                    }
                }
            }
        }
        let mut term = func.block(b).term.clone();
        if let Some(t) = &mut term {
            t.rewrite_values(map);
        }
        let nb = bmap[&b];
        if let Some(&loc) = func.term_locs.get(&b) {
            func.term_locs.insert(nb, loc);
        }
        func.block_mut(nb).insts = insts;
        func.block_mut(nb).term = term;
        for &t in blocks {
            super::byte_scan::retarget(func, nb, t, bmap[&t]);
        }
    }
    (bmap, vmap)
}

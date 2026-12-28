//! GVN / CSE on numeric MIR (COI-269 same-block, COI-284 cross-block).
//!
//! The stack-IL `local_cse` (later `hir::cse`, folded in here) refused `DIV`/`MOD`/`DIVF`/`MODF`.
//! After dense lower, those ops are ordinary SSA bins. Same-block numbering removes
//! a second divide in one block (`mir_cse_divf`). Dominator availability plus
//! fully-anticipated fork PRE share expressions across blocks
//! (`mir_gvn_divf`).

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use super::func::{MirFunc, resolve};
use super::inst::{
    BlockId, MirBinOp, MirCastKind, MirCmpOp, MirConst, MirInst, MirUnaryOp, ValueId,
};
use super::licm::Dominators;
use super::ty::MirTy;

/// Same-block value numbering. Returns how many instructions were removed.
///
/// Besides operators, a scalar read of the heap (an element, a field, a
/// length), a field's or an element's object word, or a pure call's scalar
/// reads the earlier one, until something between may write the heap (or resize,
/// for a length). Such reads carry on into a block whose one predecessor
/// is the block before it: `if v[t] < x { x = v[t]; }` reads `v[t]` once
/// (#3099).
pub fn cse(func: &mut MirFunc) -> usize {
    let mut subst: HashMap<ValueId, ValueId> = HashMap::default();
    let pure_calls = std::mem::take(&mut func.pure_calls);
    let steady_calls = std::mem::take(&mut func.steady_calls);
    let calls = super::effects::CallFacts { pure: &pure_calls, steady: &steady_calls, lengths_steady: func.lengths_steady };
    let types = std::mem::take(&mut func.types);
    let preds = func.preds();
    // The scalar reads each block ends with, for a successor it is the one
    // predecessor of (that block dominates it, and nothing runs between).
    let mut reads_out: HashMap<BlockId, HashMap<ReadKey, ValueId>> = HashMap::default();
    for block in &mut func.blocks {
        let mut avail: HashMap<ExprKey, ValueId> = HashMap::default();
        let mut reads: HashMap<ReadKey, ValueId> = match preds.get(block.id.index()).map(|p| p.as_slice()) {
            Some(&[p]) if p != block.id => reads_out.get(&p).cloned().unwrap_or_default(),
            _ => HashMap::default(),
        };
        for inst in &mut block.insts {
            inst.rewrite_values(|v| resolve(&subst, v));
            if inst.is_phi() {
                continue;
            }
            let dest = inst.dest();
            let ty = |v: ValueId| types.get(v.index()).copied().unwrap_or(MirTy::Value);
            if let Some(key) = expr_key(inst, &ty) {
                if let Some(&prev) = avail.get(&key) {
                    subst.insert(dest, prev);
                } else {
                    avail.insert(key, dest);
                }
                continue;
            }
            if let Some(key) = read_key(inst, &pure_calls, &func.invariant_loads, &ty) {
                match reads.get(&key) {
                    // A value a store put there reads as itself when its
                    // word is the load's.
                    Some(&prev) if ty(prev) == ty(dest) => {
                        subst.insert(dest, prev);
                    }
                    _ => {
                        reads.insert(key, dest);
                    }
                }
                continue;
            }
            let writes = Writes {
                elements: inst.writes_elements(&calls),
                fields: inst.writes_fields(&calls),
                field_slot: inst.field_slot_written(&calls),
                lengths: inst.may_resize(&calls),
            };
            if writes.elements || writes.fields || writes.lengths {
                reads.retain(|k, _| !k.killed_by(&writes, &ty));
            }
            // A number stored to a field is what the next read of it gets.
            if let MirInst::HeapFieldStore { object, value, index, scalar: true, .. } = *inst
                && writes.field_slot == Some(index)
                && matches!(ty(value), MirTy::I64 | MirTy::F64 | MirTy::Bool)
            {
                reads.insert(ReadKey::Field { object, index }, value);
            }
        }
        if let Some(term) = &mut block.term {
            term.rewrite_values(|v| resolve(&subst, v));
        }
        // Only a number carries on: a heap word read again in the next
        // block is a fresh borrow there, and reusing the first one keeps
        // it live (and counted) across the edge.
        let ty = |v: ValueId| types.get(v.index()).copied().unwrap_or(MirTy::Value);
        reads.retain(|_, v| matches!(ty(*v), MirTy::I64 | MirTy::F64 | MirTy::Bool));
        reads_out.insert(block.id, reads);
    }
    func.pure_calls = pure_calls;
    func.steady_calls = steady_calls;
    func.types = types;
    if subst.is_empty() {
        return 0;
    }
    apply_subst(func, &subst)
}

/// Drops a number field's store that a later store of the same field of
/// the same object word overwrites in its block, with nothing between that
/// could see the first one's number: no read of that slot (of any object),
/// no call or native that may read the heap, no allocation or safepoint (a
/// finalizer may run there), and nothing that may trap (a cleanup pad or a
/// caller may read the field after the unwind). A counted store moves
/// counts and stays. Returns how many stores it removed.
pub fn dead_field_stores(func: &mut MirFunc) -> usize {
    let mut subst: HashMap<ValueId, ValueId> = HashMap::default();
    for bi in 0..func.blocks.len() {
        let mut dead: HashSet<usize> = HashSet::default();
        // The last store of each (object, slot) nothing has seen since.
        let mut pending: HashMap<(ValueId, u32), usize> = HashMap::default();
        let block = &func.blocks[bi];
        for (i, inst) in block.insts.iter().enumerate() {
            match *inst {
                MirInst::HeapFieldStore { object, index, scalar: true, owned: None, .. } => {
                    if let Some(prev) = pending.insert((object, index), i) {
                        dead.insert(prev);
                    }
                }
                // A read of the slot may be of the same object under
                // another word.
                MirInst::ProductLoad { slot, .. } => pending.retain(|&(_, s), _| s != slot),
                MirInst::Const { .. } | MirInst::Cmp { .. } | MirInst::Cast { .. } => {}
                MirInst::Bin { .. } | MirInst::Unary { .. } if !inst.may_trap(func) => {}
                MirInst::HostInvoke { .. } if host_key(inst, &|v| func.ty(v)).is_some() => {}
                _ => pending.clear(),
            }
        }
        if dead.is_empty() {
            continue;
        }
        let block = &mut func.blocks[bi];
        for &i in &dead {
            if let MirInst::HeapFieldStore { dest, value, .. } = block.insts[i] {
                subst.insert(dest, value);
            }
        }
        let mut at = 0;
        block.insts.retain(|_| {
            at += 1;
            !dead.contains(&(at - 1))
        });
    }
    func.replace_uses(&subst);
    subst.len()
}

/// A scalar heap read or pure call, for [`cse`].
#[derive(Clone, PartialEq, Eq, Hash)]
enum ReadKey {
    Index { array: ValueId, index: ValueId },
    Field { object: ValueId, index: u32 },
    /// A `readonly class` instance's field: no write changes it (#1560).
    FixedField { object: ValueId, index: u32 },
    /// An element or the length of an array no code writes (#1561).
    FixedIndex { array: ValueId, index: ValueId },
    FixedLen { array: ValueId },
    Len { array: ValueId },
    Call { target: crate::bodies::Label, args: Vec<ValueId> },
}

/// What one instruction may change, for [`ReadKey::killed_by`].
struct Writes {
    elements: bool,
    fields: bool,
    /// With `fields`: the one slot written, when a field store is all it is.
    field_slot: Option<u32>,
    lengths: bool,
}

impl ReadKey {
    /// An element store does not change a field, nor a field store an
    /// element (#1559).
    fn killed_by(&self, w: &Writes, ty: &impl Fn(ValueId) -> MirTy) -> bool {
        match self {
            Self::Index { .. } => w.elements,
            Self::Field { index, .. } => w.fields && w.field_slot.is_none_or(|s| s == *index),
            Self::FixedField { .. } | Self::FixedIndex { .. } | Self::FixedLen { .. } => false,
            Self::Len { .. } => w.lengths,
            Self::Call { args, .. } => (w.elements || w.fields || w.lengths) && args.iter().any(|&a| reads_heap(ty(a))),
        }
    }
}

/// A word a callee may read the heap through.
pub(super) fn reads_heap(ty: MirTy) -> bool {
    ty.is_heap_word() || ty == MirTy::Value
}

fn read_key(
    inst: &MirInst,
    pure_calls: &HashSet<ValueId>,
    invariant_loads: &HashSet<ValueId>,
    ty: &impl Fn(ValueId) -> MirTy,
) -> Option<ReadKey> {
    // A field's or an element's object word too: the second read of
    // `self.vals` or `ps[i]` borrows from the object or the array as the
    // first one does, and a write that may change the slot ends both.
    let slot_word = matches!(inst, MirInst::ProductLoad { .. } | MirInst::Index { .. }) && ty(inst.dest()).is_heap_word();
    if !ty(inst.dest()).is_numeric() && !slot_word {
        return None;
    }
    Some(match inst {
        MirInst::Index { dest, array, index, .. } if invariant_loads.contains(dest) => {
            ReadKey::FixedIndex { array: *array, index: *index }
        }
        MirInst::ArrayLen { dest, array } if invariant_loads.contains(dest) => ReadKey::FixedLen { array: *array },
        MirInst::Index { array, index, .. } => ReadKey::Index { array: *array, index: *index },
        MirInst::ProductLoad { dest, object, slot } if invariant_loads.contains(dest) => {
            ReadKey::FixedField { object: *object, index: *slot }
        }
        MirInst::ProductLoad { object, slot, .. } => ReadKey::Field { object: *object, index: *slot },
        MirInst::ArrayLen { array, .. } => ReadKey::Len { array: *array },
        MirInst::Call { dest, target, args, dest_hi: None, .. } if pure_calls.contains(dest) => ReadKey::Call { target: *target, args: args.clone() },
        _ => return None,
    })
}

/// Dominator GVN plus fully-anticipated fork PRE (COI-284).
/// Cheap `Const` stays same-block so codegen can keep immediates as operands.
pub fn gvn(func: &mut MirFunc) -> usize {
    let mut removed = 0;
    for _ in 0..4 {
        removed += gvn_dom(func);
        if pre_fully_anticipated(func) == 0 {
            break;
        }
    }
    removed += gvn_dom(func);
    removed
}


fn gvn_dom(func: &mut MirFunc) -> usize {
    let n = func.blocks.len();
    if n == 0 {
        return 0;
    }
    let preds = func.preds();
    let dom = Dominators::new(func, &preds);
    let order = rpo(func);
    let defined_in = def_blocks(func);

    let mut subst: HashMap<ValueId, ValueId> = HashMap::default();
    let mut avail_out: Vec<HashMap<ExprKey, ValueId>> = vec![HashMap::default(); n];
    let types = std::mem::take(&mut func.types);
    let ty = |v: ValueId| types.get(v.index()).copied().unwrap_or(MirTy::Value);

    for bid in order {
        let mut avail = match dom.idom(bid) {
            Some(p) => avail_out[p.index()].clone(),
            None => HashMap::default(),
        };
        let block = func.block_mut(bid);
        for inst in &mut block.insts {
            inst.rewrite_values(|v| resolve(&subst, v));
            if inst.is_phi() {
                continue;
            }
            let dest = inst.dest();
            if let Some(key) = expr_key(inst, &ty) {
                if let Some(&prev) = avail.get(&key) {
                    let local = defined_in.get(prev.index()).copied().flatten() == Some(bid);
                    if matches!(key, ExprKey::Const(_)) && !local {
                        avail.insert(key, dest);
                    } else {
                        subst.insert(dest, prev);
                    }
                } else {
                    avail.insert(key, dest);
                }
            }
        }
        if let Some(term) = &mut block.term {
            term.rewrite_values(|v| resolve(&subst, v));
        }
        avail_out[bid.index()] = avail;
    }
    func.types = types;

    if subst.is_empty() {
        return 0;
    }
    apply_subst(func, &subst)
}

/// Hoist an expression to a fork when every successor computes it and the
/// operands already dominate the fork. Integer `Div`/`Rem` stay (trap).
fn pre_fully_anticipated(func: &mut MirFunc) -> usize {
    let n = func.blocks.len();
    if n == 0 {
        return 0;
    }
    let preds = func.preds();
    let dom = Dominators::new(func, &preds);
    let def_at = def_blocks(func);
    let forks: Vec<(BlockId, Vec<BlockId>)> = func
        .blocks
        .iter()
        .filter_map(|b| {
            let succs = b.term.as_ref()?.succs();
            if succs.len() >= 2 {
                Some((b.id, succs))
            } else {
                None
            }
        })
        .collect();

    let mut inserted = 0;
    for (bid, succs) in forks {
        let ty = |v: ValueId| func.ty(v);
        let local: HashSet<ExprKey> = func.block(bid).insts.iter().filter_map(|i| expr_key(i, &ty)).collect();
        let mut inter: Option<HashSet<ExprKey>> = None;
        for s in &succs {
            let keys = anticipated_in(func, *s, bid, &dom, &def_at);
            inter = Some(match inter {
                None => keys,
                Some(acc) => acc.intersection(&keys).copied().collect(),
            });
        }
        let Some(keys) = inter else {
            continue;
        };
        for key in keys {
            if local.contains(&key) {
                continue;
            }
            if !pre_safe(func, &key) {
                continue;
            }
            let Some(ty) = key_ty(func, &key) else {
                continue;
            };
            let dest = ValueId(func.types.len() as u32);
            func.types.push(ty);
            let inst = inst_from_key(key, dest);
            let block = func.block_mut(bid);
            block.insts.push(inst);
            inserted += 1;
        }
    }
    inserted
}

fn anticipated_in(
    func: &MirFunc,
    succ: BlockId,
    fork: BlockId,
    dom: &Dominators,
    def_at: &[Option<BlockId>],
) -> HashSet<ExprKey> {
    let mut out = HashSet::default();
    for inst in &func.block(succ).insts {
        if inst.is_phi() {
            continue;
        }
        let Some(key) = expr_key(inst, &|v| func.ty(v)) else {
            continue;
        };
        if !pre_safe(func, &key) {
            continue;
        }
        if key_operands(&key)
            .into_iter()
            .all(|v| available_at(v, fork, dom, def_at))
        {
            out.insert(key);
        }
    }
    out
}

fn available_at(
    v: ValueId,
    at: BlockId,
    dom: &Dominators,
    def_at: &[Option<BlockId>],
) -> bool {
    let Some(db) = def_at.get(v.index()).and_then(|b| *b) else {
        return true;
    };
    db == at || dom.dominates(db, at)
}

fn def_blocks(func: &MirFunc) -> Vec<Option<BlockId>> {
    let mut at = vec![None; func.types.len()];
    for &p in &func.params {
        at[p.index()] = Some(func.entry);
    }
    for block in &func.blocks {
        for inst in &block.insts {
            for d in inst.dests() {
                at[d.index()] = Some(block.id);
            }
        }
    }
    at
}

/// Whether an expression may be computed at a fork ahead of the successors
/// that compute it. Int arithmetic that can trap (`/ %`, `+ - *` and
/// negation on overflow, shifts on a bad count) stays put: moving it ahead of a successor's
/// output or call would change what runs before the panic.
fn pre_safe(func: &MirFunc, key: &ExprKey) -> bool {
    match *key {
        ExprKey::Const(_) => false,
        ExprKey::Bin {
            op: MirBinOp::Div | MirBinOp::Rem | MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul | MirBinOp::Pow | MirBinOp::Shl | MirBinOp::Shr,
            ty,
            ..
        } if !ty.is_float() => false,
        ExprKey::Unary { op: MirUnaryOp::Neg, src } if func.ty(src).is_int() => false,
        // A native call costs more than the branch it would run ahead of
        // when only one successor is taken; dominance reuse is enough.
        ExprKey::Host { .. } => false,
        ExprKey::Bin { .. }
        | ExprKey::Cmp { .. }
        | ExprKey::Unary { .. }
        | ExprKey::Cast { .. }
        | ExprKey::Select { .. } => true,
    }
}

fn key_ty(func: &MirFunc, key: &ExprKey) -> Option<MirTy> {
    Some(match *key {
        ExprKey::Const(c) => c.ty(),
        ExprKey::Bin { ty, .. } => ty,
        ExprKey::Cmp { .. } => MirTy::Bool,
        ExprKey::Unary {
            op: MirUnaryOp::Not,
            ..
        } => MirTy::Bool,
        ExprKey::Unary { src, .. } => func.ty(src),
        ExprKey::Cast { to, .. } => to,
        ExprKey::Select { ty, .. } => ty,
        ExprKey::Host { ty, .. } => ty,
    })
}

fn key_operands(key: &ExprKey) -> Vec<ValueId> {
    match *key {
        ExprKey::Const(_) => Vec::new(),
        ExprKey::Bin { a, b, .. } | ExprKey::Cmp { a, b, .. } => vec![a, b],
        ExprKey::Unary { src, .. } | ExprKey::Cast { src, .. } => vec![src],
        ExprKey::Select { c, t, e, .. } => vec![c, t, e],
        ExprKey::Host { n, args, .. } => args[..n as usize].to_vec(),
    }
}

fn inst_from_key(key: ExprKey, dest: ValueId) -> MirInst {
    match key {
        ExprKey::Const(c) => MirInst::Const { dest, c },
        ExprKey::Bin { op, ty, a, b } => MirInst::Bin {
            dest,
            op,
            ty,
            lhs: a,
            rhs: b,
        },
        ExprKey::Cmp { op, ty, a, b } => MirInst::Cmp {
            dest,
            op,
            ty,
            lhs: a,
            rhs: b,
        },
        ExprKey::Unary { op, src } => MirInst::Unary { dest, op, src },
        ExprKey::Select { ty, c, t, e } => MirInst::Select { dest, ty, cond: c, then: t, els: e },
        ExprKey::Cast { kind, to, src } => MirInst::Cast {
            dest,
            kind,
            to,
            src,
        },
        ExprKey::Host { native_id, layout, n, args, .. } => MirInst::HostInvoke {
            dest,
            dest_hi: None,
            native_id,
            layout,
            args: args[..n as usize].to_vec(),
        },
    }
}

fn apply_subst(func: &mut MirFunc, subst: &HashMap<ValueId, ValueId>) -> usize {
    func.replace_uses(subst);
    let removed: HashSet<ValueId> = subst.keys().copied().collect();
    for block in &mut func.blocks {
        block.insts.retain(|i| !removed.contains(&i.dest()));
    }
    dce(func);
    removed.len()
}

fn rpo(func: &MirFunc) -> Vec<BlockId> {
    let n = func.blocks.len();
    let mut seen = vec![false; n];
    let mut post = Vec::new();
    fn dfs(func: &MirFunc, b: BlockId, seen: &mut [bool], post: &mut Vec<BlockId>) {
        let i = b.index();
        if i >= seen.len() || seen[i] {
            return;
        }
        seen[i] = true;
        if let Some(term) = &func.block(b).term {
            for s in term.successors() {
                dfs(func, s, seen, post);
            }
        }
        post.push(b);
    }
    dfs(func, func.entry, &mut seen, &mut post);
    post.reverse();
    for (i, seen_i) in seen.iter().enumerate().take(n) {
        if !seen_i {
            post.push(BlockId(i as u32));
        }
    }
    post
}

pub(super) fn dce(func: &mut MirFunc) {
    let mut live: HashSet<ValueId> = HashSet::default();
    for term in func.blocks.iter().filter_map(|b| b.term.as_ref()) {
        // A match's payloads keep the `MatchPayload`s that name them.
        live.extend(term.uses().chain(term.binds().iter().copied()));
    }
    // An op that can panic stays for its trap even when its value is dead.
    let traps: HashSet<ValueId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| i.may_trap(func))
        .map(MirInst::dest)
        .collect();
    let mut changed = true;
    while changed {
        changed = false;
        for block in &func.blocks {
            for inst in block.insts.iter().rev() {
                if inst.dests().any(|d| live.contains(&d)) || inst.is_effect_barrier() || traps.contains(&inst.dest()) {
                    for o in inst.operands() {
                        if live.insert(o) {
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    // A last match arm unpacks every payload word of its variant at once
    // (`Unpack` takes the variant's arity), so a live payload read keeps
    // the other reads of the same scrutinee in its block.
    let live_ref = &live;
    let unpacked: HashSet<(usize, ValueId)> = func
        .blocks
        .iter()
        .enumerate()
        .flat_map(|(b, block)| {
            block.insts.iter().filter_map(move |i| match i {
                MirInst::MatchPayload { dest, scrutinee, .. } if live_ref.contains(dest) => Some((b, *scrutinee)),
                _ => None,
            })
        })
        .collect();
    for (b, block) in func.blocks.iter_mut().enumerate() {
        // A φ is live only through a live use; one nothing reads (an
        // `Option` tag after its `match` folded) would still copy its
        // incomings on every edge, whose own defs are gone.
        block.insts.retain(|i| {
            i.is_effect_barrier()
                || traps.contains(&i.dest())
                || i.dests().any(|d| live.contains(&d))
                || matches!(i, MirInst::MatchPayload { scrutinee, .. } if unpacked.contains(&(b, *scrutinee)))
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ExprKey {
    Const(MirConst),
    Bin {
        op: MirBinOp,
        ty: MirTy,
        a: ValueId,
        b: ValueId,
    },
    Cmp {
        op: MirCmpOp,
        ty: MirTy,
        a: ValueId,
        b: ValueId,
    },
    Unary {
        op: MirUnaryOp,
        src: ValueId,
    },
    Cast {
        kind: MirCastKind,
        to: MirTy,
        src: ValueId,
    },
    Select {
        ty: MirTy,
        c: ValueId,
        t: ValueId,
        e: ValueId,
    },
    /// A pure native's one number ([`host_key`]): unused argument slots
    /// hold [`NO_ARG`].
    Host {
        native_id: u16,
        layout: u8,
        ty: MirTy,
        n: u8,
        args: [ValueId; HOST_KEY_ARGS],
    },
}

/// The most arguments a [`ExprKey::Host`] keeps.
const HOST_KEY_ARGS: usize = 3;
const NO_ARG: ValueId = ValueId(u32::MAX);

/// A pure native that answers one number from number arguments
/// (`host.mem_layout K`, `host.num_wrapping_add x, y`): the same arguments
/// give the same answer, so a second call reads the first. Not one whose
/// answer is a heap word (two allocations would share one identity), not
/// one that reads the heap through an argument, and not the cleanup-pad
/// end or a failed `requires`, which are marked pure but never return.
fn host_key(inst: &MirInst, ty: &impl Fn(ValueId) -> MirTy) -> Option<ExprKey> {
    let MirInst::HostInvoke { dest, dest_hi: None, native_id, layout, ref args } = *inst else {
        return None;
    };
    let number = |t: MirTy| matches!(t, MirTy::I64 | MirTy::F64 | MirTy::Bool);
    if !super::effects::host_may_hoist(native_id)
        || matches!(native_id, common::UNWIND_RESUME_ID | common::CONTRACT_FAIL_ID)
        || args.len() > HOST_KEY_ARGS
        || !number(ty(dest))
        || !args.iter().all(|&a| number(ty(a)))
    {
        return None;
    }
    let mut key_args = [NO_ARG; HOST_KEY_ARGS];
    key_args[..args.len()].copy_from_slice(args);
    Some(ExprKey::Host { native_id, layout, ty: ty(dest), n: args.len() as u8, args: key_args })
}

fn expr_key(inst: &MirInst, ty: &impl Fn(ValueId) -> MirTy) -> Option<ExprKey> {
    Some(match *inst {
        MirInst::Const { c, .. } => ExprKey::Const(c),
        MirInst::Bin {
            op, ty, lhs, rhs, ..
        } => {
            let (a, b) = if commutes(op) && rhs < lhs {
                (rhs, lhs)
            } else {
                (lhs, rhs)
            };
            ExprKey::Bin { op, ty, a, b }
        }
        MirInst::Cmp {
            op, ty, lhs, rhs, ..
        } => {
            let (op, a, b) = if commutes_cmp(op) && rhs < lhs {
                (op, rhs, lhs)
            } else {
                (op, lhs, rhs)
            };
            ExprKey::Cmp { op, ty, a, b }
        }
        MirInst::Unary { op, src, .. } => ExprKey::Unary { op, src },
        MirInst::Cast { kind, to, src, .. } => ExprKey::Cast { kind, to, src },
        MirInst::Select { ty, cond, then, els, .. } => ExprKey::Select { ty, c: cond, t: then, e: els },
        MirInst::HostInvoke { .. } => return host_key(inst, ty),
        MirInst::Phi { .. }
        | MirInst::Ffi { .. }
        | MirInst::ExternCall { .. }
        | MirInst::Call { .. }
        | MirInst::CallIndirect { .. }
        | MirInst::MatchPayload { .. }
        | MirInst::ProductLoad { .. }
        | MirInst::HeapFieldStore { .. }
        | MirInst::Index { .. }
        | MirInst::StoreIndex { .. }
        | MirInst::LaneIndex { .. }
        | MirInst::LaneStore { .. }
        | MirInst::LanePush { .. }
        | MirInst::LanesToWords { .. }
        | MirInst::ArrayLen { .. }
        | MirInst::ResumeCoro { .. }
        | MirInst::Yield { .. }
        | MirInst::DoneCoro { .. }
        | MirInst::YieldWord { .. }
        | MirInst::ResumeWord { .. }
        | MirInst::LoadStatic { .. }
        | MirInst::StoreStatic { .. }
        | MirInst::HomeLoad { .. }
        | MirInst::HomeStore { .. }
        | MirInst::ClearWord { .. }
        | MirInst::KeepAlive { .. }
        | MirInst::Probe { .. }
        | MirInst::ArrayPush { .. }
        | MirInst::Alloc { .. }
        | MirInst::GcBarrier { .. }
        | MirInst::String { .. }
        | MirInst::CodePtr { .. }
        | MirInst::Print { .. }
        | MirInst::FreeEarly { .. }
        | MirInst::Panic { .. }
        | MirInst::Stringify { .. }
        | MirInst::Cow { .. }
        | MirInst::CowIndex { .. }
        | MirInst::CowPin { .. }
        | MirInst::CowUnpin { .. }
        | MirInst::RcInc { .. }
        | MirInst::RcDec { .. }
        | MirInst::RcReuse { .. }
        | MirInst::AllocAt { .. }
        | MirInst::StrEq { .. }
        | MirInst::ByteScan { .. }
        | MirInst::VecLoop { .. } => {
            return None
        }
    })
}

fn commutes(op: MirBinOp) -> bool {
    matches!(
        op,
        MirBinOp::Add | MirBinOp::Mul | MirBinOp::BitAnd | MirBinOp::BitOr | MirBinOp::Xor
    )
}

fn commutes_cmp(op: MirCmpOp) -> bool {
    matches!(op, MirCmpOp::Eq | MirCmpOp::Ne)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::builder::MirBuilder;
    use crate::mir::{MirBinOp, MirConst, MirTy};

    /// A coverage probe counts a run: nothing reads its token, and it stays.
    #[test]
    fn dce_keeps_a_coverage_probe() {
        let mut b = MirBuilder::new("probe");
        let x = b.add_param(MirTy::I64).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(x)).unwrap();
        let mut f = b.finish().unwrap();
        let token = ValueId(f.types.len() as u32);
        f.types.push(MirTy::Bool);
        let entry = f.entry.index();
        f.blocks[entry].insts.push(MirInst::Probe { dest: token, id: 0 });
        dce(&mut f);
        assert!(f.blocks[entry].insts.iter().any(|i| matches!(i, MirInst::Probe { .. })), "{f}");
        assert!(MirInst::Probe { dest: token, id: 0 }.is_effect_barrier());
    }

    /// A pure two-word native whose first word is unused: its second word
    /// still keeps it.
    #[test]
    fn dce_keeps_a_pair_read_through_its_second_word() {
        let mut b = MirBuilder::new("pair");
        let x = b.add_param(MirTy::I64).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(x)).unwrap();
        let mut f = b.finish().unwrap();
        let (lo, hi) = (ValueId(f.types.len() as u32), ValueId(f.types.len() as u32 + 1));
        f.types.extend([MirTy::I64, MirTy::I64]);
        assert!(super::super::effects::host_is_pure(common::MATH_SIN_ID));
        let entry = f.entry.index();
        f.blocks[entry].insts.push(MirInst::HostInvoke {
            dest: lo,
            dest_hi: Some(hi),
            native_id: common::MATH_SIN_ID,
            layout: common::HOST_ENUM_LAYOUT_PAIR as u8,
            args: vec![x],
        });
        f.blocks[entry].term = Some(super::super::inst::Terminator::Return { lo: Some(hi), hi: None, more: Vec::new() });
        dce(&mut f);
        assert!(f.blocks[entry].insts.iter().any(|i| i.dests().any(|d| d == hi)), "{f}");
    }

    fn count_bin(func: &MirFunc, op: MirBinOp) -> usize {
        func.blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .filter(|i| matches!(i, MirInst::Bin { op: o, .. } if *o == op))
            .count()
    }

    #[test]
    fn cse_same_block_fdiv() {
        let mut b = MirBuilder::new("div");
        let x = b.add_param(MirTy::F64).unwrap();
        let y = b.add_param(MirTy::F64).unwrap();
        let a = b.ins_binop(MirBinOp::Div, x, y).unwrap();
        let c = b.ins_binop(MirBinOp::Div, x, y).unwrap();
        let p = b.ins_binop(MirBinOp::Mul, a, c).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(p)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 2);
        assert!(cse(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 1);
        assert_eq!(count_bin(&f, MirBinOp::Mul), 1);
    }

    #[test]
    fn cse_commutes_mul() {
        let mut b = MirBuilder::new("mul");
        let x = b.add_param(MirTy::F64).unwrap();
        let y = b.add_param(MirTy::F64).unwrap();
        let a = b.ins_binop(MirBinOp::Mul, x, y).unwrap();
        let c = b.ins_binop(MirBinOp::Mul, y, x).unwrap();
        let s = b.ins_binop(MirBinOp::Add, a, c).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(s)).unwrap();
        let mut f = b.finish().unwrap();
        assert!(cse(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Mul), 1);
    }

    #[test]
    fn cse_does_not_commute_div() {
        let mut b = MirBuilder::new("div_order");
        let x = b.add_param(MirTy::F64).unwrap();
        let y = b.add_param(MirTy::F64).unwrap();
        let a = b.ins_binop(MirBinOp::Div, x, y).unwrap();
        let c = b.ins_binop(MirBinOp::Div, y, x).unwrap();
        let s = b.ins_binop(MirBinOp::Add, a, c).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(s)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(cse(&mut f), 0);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 2);
    }

    #[test]
    fn cse_const_and_dce() {
        let mut b = MirBuilder::new("k");
        let _x = b.add_param(MirTy::I64).unwrap();
        let c0 = b.ins_const(MirConst::I64(1)).unwrap();
        let c1 = b.ins_const(MirConst::I64(1)).unwrap();
        let s = b.ins_binop(MirBinOp::Add, c0, c1).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(s)).unwrap();
        let mut f = b.finish().unwrap();
        assert!(cse(&mut f) >= 1);
        f.verify().unwrap();
        let consts = f
            .blocks
            .iter()
            .flat_map(|bl| bl.insts.iter())
            .filter(|i| matches!(i, MirInst::Const { .. }))
            .count();
        assert_eq!(consts, 1);
    }

    #[test]
    fn gvn_reuses_dominating_fdiv() {
        let mut b = MirBuilder::new("dom");
        let x = b.add_param(MirTy::F64).unwrap();
        let y = b.add_param(MirTy::F64).unwrap();
        let t = b.create_block();
        let e = b.create_block();
        let q = b.ins_binop(MirBinOp::Div, x, y).unwrap();
        let z = b.ins_const(MirConst::f64(0.0)).unwrap();
        let c = b.ins_cmp(crate::mir::MirCmpOp::Gt, x, z).unwrap();
        b.branch(c, t, e).unwrap();
        b.switch_to_block(t);
        let q2 = b.ins_binop(MirBinOp::Div, x, y).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(q2)).unwrap();
        b.switch_to_block(e);
        b.ret(Some(q)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 2);
        assert!(gvn(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 1);
    }

    #[test]
    fn pre_hoists_diamond_fdiv() {
        let mut b = MirBuilder::new("pre");
        let x = b.add_param(MirTy::F64).unwrap();
        let y = b.add_param(MirTy::F64).unwrap();
        let t = b.create_block();
        let e = b.create_block();
        let z = b.ins_const(MirConst::f64(0.0)).unwrap();
        let c = b.ins_cmp(crate::mir::MirCmpOp::Gt, x, z).unwrap();
        b.branch(c, t, e).unwrap();
        b.switch_to_block(t);
        let q1 = b.ins_binop(MirBinOp::Div, x, y).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(q1)).unwrap();
        b.switch_to_block(e);
        let q2 = b.ins_binop(MirBinOp::Div, x, y).unwrap();
        b.ret(Some(q2)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 2);
        assert!(gvn(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 1);
        let fork_divs = f.blocks[0]
            .insts
            .iter()
            .filter(|i| {
                matches!(
                    i,
                    MirInst::Bin {
                        op: MirBinOp::Div,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(fork_divs, 1, "PRE must hoist fdiv onto the fork");
    }

    #[test]
    fn pre_refuses_int_div() {
        let mut b = MirBuilder::new("idiv");
        let x = b.add_param(MirTy::I64).unwrap();
        let y = b.add_param(MirTy::I64).unwrap();
        let t = b.create_block();
        let e = b.create_block();
        let z = b.ins_const(MirConst::I64(0)).unwrap();
        let c = b.ins_cmp(crate::mir::MirCmpOp::Gt, x, z).unwrap();
        b.branch(c, t, e).unwrap();
        b.switch_to_block(t);
        let q1 = b.ins_binop(MirBinOp::Div, x, y).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(q1)).unwrap();
        b.switch_to_block(e);
        let q2 = b.ins_binop(MirBinOp::Div, x, y).unwrap();
        b.ret(Some(q2)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(gvn(&mut f), 0);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 2);
    }

    #[test]
    fn pre_does_not_hoist_one_arm() {
        let mut b = MirBuilder::new("one");
        let x = b.add_param(MirTy::F64).unwrap();
        let y = b.add_param(MirTy::F64).unwrap();
        let t = b.create_block();
        let e = b.create_block();
        let z = b.ins_const(MirConst::f64(0.0)).unwrap();
        let c = b.ins_cmp(crate::mir::MirCmpOp::Gt, x, z).unwrap();
        b.branch(c, t, e).unwrap();
        b.switch_to_block(t);
        let q1 = b.ins_binop(MirBinOp::Div, x, y).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(q1)).unwrap();
        b.switch_to_block(e);
        b.ret(Some(x)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(gvn(&mut f), 0);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 1);
    }

    fn count(func: &MirFunc, pred: impl Fn(&MirInst) -> bool) -> usize {
        func.blocks.iter().flat_map(|b| &b.insts).filter(|i| pred(i)).count()
    }

    fn parse(body: &str) -> MirFunc {
        let src = format!("func @f(v0: heapref, v1: i64) -> i64 {{\nbb0:\n{body}\n}}\n");
        let f = crate::mir::parse_func(&src).expect(&src);
        f.verify().unwrap();
        f
    }

    #[test]
    fn repeated_element_read_reads_the_first() {
        let mut f = parse("    v2 = index v0, v1\n    v3 = index v0, v1\n    v4 = iadd v2, v3\n    return v4");
        assert_eq!(cse(&mut f), 1);
        f.verify().unwrap();
        assert_eq!(count(&f, |i| matches!(i, MirInst::Index { .. })), 1);
    }

    #[test]
    fn store_between_element_reads_keeps_both() {
        let mut f = parse("    v2 = index v0, v1\n    v5 = storeindex v0, v1, v1\n    v3 = index v0, v1\n    v4 = iadd v2, v3\n    return v4");
        cse(&mut f);
        f.verify().unwrap();
        assert_eq!(count(&f, |i| matches!(i, MirInst::Index { .. })), 2);
    }

    #[test]
    fn element_store_does_not_kill_field_reads() {
        let mut f = parse("    v2 = productload v0, 0\n    v5 = storeindex v0, v1, v1\n    v3 = productload v0, 0\n    v4 = iadd v2, v3\n    return v4");
        assert_eq!(cse(&mut f), 1);
        f.verify().unwrap();
        assert_eq!(count(&f, |i| matches!(i, MirInst::ProductLoad { .. })), 1);
    }

    #[test]
    fn field_store_kills_field_reads_not_element_reads() {
        let mut f = parse(
            "    v2 = productload v0, 0\n    v6 = index v0, v1\n    v5 = heapsetfield.slot v0, v1, 0\n    v3 = productload v0, 0\n    v7 = index v0, v1\n    v4 = iadd v2, v3\n    v8 = iadd v4, v6\n    v9 = iadd v8, v7\n    return v9",
        );
        assert_eq!(cse(&mut f), 1);
        f.verify().unwrap();
        assert_eq!(count(&f, |i| matches!(i, MirInst::ProductLoad { .. })), 2);
        assert_eq!(count(&f, |i| matches!(i, MirInst::Index { .. })), 1);
    }

    #[test]
    fn readonly_class_field_read_survives_field_stores() {
        // #1560: the second read of a readonly class instance's field is
        // the first, across a field store.
        let mut f = parse("    v2 = productload v0, 0\n    v5 = heapsetfield.slot v0, v1, 1\n    v3 = productload v0, 0\n    v4 = iadd v2, v3\n    return v4");
        f.invariant_loads.extend([ValueId(2), ValueId(3)]);
        assert_eq!(cse(&mut f), 1);
        f.verify().unwrap();
        assert_eq!(count(&f, |i| matches!(i, MirInst::ProductLoad { .. })), 1);
    }

    #[test]
    fn pure_call_reads_the_first_until_the_heap_changes() {
        let body = "    v2 = call.i64 7 v0\n    v3 = call.i64 7 v0\n    v5 = call.i64 9 v1\n    v6 = call.i64 7 v0\n    v4 = iadd v2, v3\n    v7 = iadd v4, v6\n    v8 = iadd v7, v5\n    return v8";
        let calls = |f: &MirFunc| count(f, |i| matches!(i, MirInst::Call { .. }));
        let mut f = parse(body);
        f.pure_calls.extend([ValueId(2), ValueId(3), ValueId(6)]);
        assert_eq!(cse(&mut f), 1);
        f.verify().unwrap();
        // The impure `call 9` may write what the pure one reads through `v0`.
        assert_eq!(calls(&f), 3);
        let mut f = parse(body);
        assert_eq!(cse(&mut f), 0, "an impure call is never shared");
        assert_eq!(calls(&f), 4);
    }

    #[test]
    fn cse_shares_repeated_literals() {
        let body = "    v2 = iconst.i64 3\n    v3 = iadd v1, v2\n    v4 = iconst.i64 3\n    v5 = iadd v3, v4\n    return v5";
        let mut f = parse(body);
        assert_eq!(cse(&mut f), 1);
    }

    fn count_index(func: &MirFunc) -> usize {
        func.blocks.iter().flat_map(|b| b.insts.iter()).filter(|i| matches!(i, MirInst::Index { .. })).count()
    }

    /// `a[i]` read before an `if` and again in its arm: the arm's only
    /// predecessor ends with the read, so the arm reuses it (#3099).
    fn read_across_branch(store_first: bool) -> MirFunc {
        read_across_branch_of(store_first, MirTy::I64)
    }

    fn read_across_branch_of(store_first: bool, elem: MirTy) -> MirFunc {
        let mut b = MirBuilder::new("across");
        let a = b.add_param(MirTy::HeapRef).unwrap();
        let i = b.add_param(MirTy::I64).unwrap();
        let c = b.add_param(MirTy::Bool).unwrap();
        let t = b.create_block();
        let e = b.create_block();
        let x = b.ins_index(a, i, elem, true).unwrap();
        b.branch(c, t, e).unwrap();
        b.switch_to_block(t);
        if store_first {
            b.ins_store_index(a, i, i, true).unwrap();
        }
        let y = b.ins_index(a, i, elem, true).unwrap();
        b.set_ret_ty(elem);
        b.ret(Some(y)).unwrap();
        b.switch_to_block(e);
        b.ret(Some(x)).unwrap();
        b.finish().unwrap()
    }

    #[test]
    fn cse_carries_a_read_into_a_single_predecessor_block() {
        let mut f = read_across_branch(false);
        assert_eq!(count_index(&f), 2);
        assert!(cse(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_index(&f), 1, "{f}");
    }

    #[test]
    fn cse_carried_read_is_killed_by_a_store() {
        let mut f = read_across_branch(true);
        cse(&mut f);
        f.verify().unwrap();
        assert_eq!(count_index(&f), 2, "{f}");
    }

    /// A heap word is not carried: reading it again is a fresh borrow, and
    /// reusing the first one would keep it live across the edge.
    #[test]
    fn cse_does_not_carry_a_heap_word_read() {
        let mut f = read_across_branch_of(false, MirTy::HeapRef);
        cse(&mut f);
        f.verify().unwrap();
        assert_eq!(count_index(&f), 2, "{f}");
    }

    #[test]
    fn a_number_stored_to_a_field_is_what_the_next_read_gets() {
        // `self.i = n; ... self.i` in one block reads `n`; a store to the
        // slot of another object in between could be the same object.
        let text = "func @f(v0: heapref, v1: heapref, v2: i64) -> i64 {
bb0:
    v3 = heapsetfield.num v0, v2, 4
    v4 = productload v0, 4
    v5 = heapsetfield.num v1, v2, 4
    v6 = productload v0, 4
    v7 = iadd v4, v6
    return v7
}";
        let mut f = crate::mir::parse_func(text).expect(text);
        f.verify().unwrap();
        cse(&mut f);
        f.verify().unwrap();
        let loads = f.blocks[0].insts.iter().filter(|i| matches!(i, MirInst::ProductLoad { .. })).count();
        assert_eq!(loads, 1, "{f}");
        assert!(f.blocks[0].insts.iter().any(|i| matches!(*i, MirInst::Bin { lhs: ValueId(2), .. })), "{f}");
    }

    fn hosts(f: &MirFunc) -> usize {
        count(f, |i| matches!(i, MirInst::HostInvoke { .. }))
    }

    /// A pure native's number with equal arguments is computed once in a
    /// block; other arguments or a native with effects keep each call.
    #[test]
    fn cse_shares_a_pure_native_with_equal_arguments() {
        let mut f = parse(
            "    v2 = host.num_wrapping_add v1, v1\n    v3 = host.num_wrapping_add v1, v1\n    v4 = host.num_wrapping_add v1, v2\n    v5 = iadd v2, v3\n    v6 = iadd v5, v4\n    return v6",
        );
        assert_eq!(cse(&mut f), 1);
        f.verify().unwrap();
        assert_eq!(hosts(&f), 2, "{f}");
        let mut g = parse("    v2 = host.clock_mono_nanos\n    v3 = host.clock_mono_nanos\n    v4 = iadd v2, v3\n    return v4");
        assert_eq!(cse(&mut g), 0);
        assert_eq!(hosts(&g), 2, "{g}");
    }

    /// A pure native with a heap argument may read what a store between
    /// changes, and one with a heap result is a fresh object each time.
    #[test]
    fn cse_keeps_a_native_that_reads_or_makes_heap_words() {
        let text = "func @f(v0: heapref, v1: i64) -> i64 {\nbb0:\n    v2 = host.mem_layout v1\n    v3 = host.mem_layout v1\n    v4 = iadd v2, v3\n    return v4\n}\n";
        let mut f = crate::mir::parse_func(text).expect(text);
        f.verify().unwrap();
        assert_eq!(cse(&mut f), 1, "{f}");
        // The same native, its argument retyped as a heap word.
        let mut g = crate::mir::parse_func(text).expect(text);
        g.types[1] = MirTy::HeapRef;
        assert_eq!(cse(&mut g), 0, "{g}");
        assert_eq!(hosts(&g), 2, "{g}");
        let mut h = crate::mir::parse_func(text).expect(text);
        h.types[2] = MirTy::HeapRef;
        h.types[3] = MirTy::HeapRef;
        assert!(expr_key(&h.blocks[0].insts[0], &|v| h.ty(v)).is_none());
    }

    /// Across blocks the dominating call is reused, and a call in both
    /// arms of a fork is not hoisted onto the fork.
    #[test]
    fn gvn_reuses_a_dominating_pure_native_and_does_not_hoist_one() {
        let dom = "func @f(v0: bool, v1: i64) -> i64 {\nbb0:\n    v2 = host.mem_layout v1\n    brif v0, bb1, bb2\nbb1:\n    v3 = host.mem_layout v1\n    return v3\nbb2:\n    return v2\n}\n";
        let mut f = crate::mir::parse_func(dom).expect(dom);
        f.verify().unwrap();
        assert!(gvn(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(hosts(&f), 1, "{f}");
        let arms = "func @f(v0: bool, v1: i64) -> i64 {\nbb0:\n    brif v0, bb1, bb2\nbb1:\n    v3 = host.mem_layout v1\n    return v3\nbb2:\n    v2 = host.mem_layout v1\n    return v2\n}\n";
        let mut g = crate::mir::parse_func(arms).expect(arms);
        g.verify().unwrap();
        assert_eq!(gvn(&mut g), 0);
        assert_eq!(hosts(&g), 2, "{g}");
        assert!(g.blocks[0].insts.is_empty(), "{g}");
    }

    fn stores(f: &MirFunc) -> usize {
        count(f, |i| matches!(i, MirInst::HeapFieldStore { .. }))
    }

    fn field_stores(between: &str) -> MirFunc {
        let text = format!(
            "func @f(v0: heapref, v1: heapref, v2: i64) -> i64 {{\nbb0:\n    v3 = heapsetfield.num v0, v2, 4\n{between}\n    v5 = heapsetfield.num v0, v2, 4\n    return v2\n}}\n"
        );
        let f = crate::mir::parse_func(&text).expect(&text);
        f.verify().unwrap();
        f
    }

    /// A number store the next store of the same field overwrites, with
    /// only arithmetic and reads of other slots between, is dropped.
    #[test]
    fn an_overwritten_number_store_is_dropped() {
        let mut f = field_stores("    v6 = iconst.i64 1\n    v7 = productload v1, 3\n    v8 = heapsetfield.num v1, v2, 4\n    v9 = icmp.slt v7, v6");
        assert_eq!(dead_field_stores(&mut f), 1);
        f.verify().unwrap();
        assert_eq!(stores(&f), 2, "{f}");
        let first = f.blocks[0].insts.iter().position(|i| matches!(i, MirInst::HeapFieldStore { .. })).unwrap();
        assert!(matches!(f.blocks[0].insts[first], MirInst::HeapFieldStore { object: ValueId(1), .. }), "{f}");
    }

    /// A read of the slot (of any object), a call, a trapping op or a
    /// counted store between keeps the first store.
    #[test]
    fn a_store_something_may_see_stays() {
        for between in [
            "    v6 = productload v1, 4",
            "    v6 = call.i64 7 v2",
            "    v6 = iadd v2, v2",
            "    v6 = heapsetfield.slot v1, v0, 2",
            "    v6 = host.clock_mono_nanos",
            "    v6 = alloc.enum[1] 0, v2",
        ] {
            let mut f = field_stores(between);
            assert_eq!(dead_field_stores(&mut f), 0, "{between}");
            assert_eq!(stores(&f), if between.contains("heapsetfield") { 3 } else { 2 }, "{f}");
        }
        // Another slot or another object word overwrites nothing.
        let text = "func @f(v0: heapref, v1: heapref, v2: i64) -> i64 {\nbb0:\n    v3 = heapsetfield.num v0, v2, 4\n    v4 = heapsetfield.num v1, v2, 4\n    v5 = heapsetfield.num v0, v2, 5\n    return v2\n}\n";
        let mut f = crate::mir::parse_func(text).expect(text);
        assert_eq!(dead_field_stores(&mut f), 0);
        assert_eq!(stores(&f), 3);
    }

    /// The dropped store's word reads as the stored number.
    #[test]
    fn a_dropped_stores_word_reads_its_value() {
        let text = "func @f(v0: heapref, v2: i64, v9: i64) -> i64 {\nbb0:\n    v3 = heapsetfield.num v0, v2, 4\n    v5 = heapsetfield.num v0, v9, 4\n    return v3\n}\n";
        let mut f = crate::mir::parse_func(text).expect(text);
        f.verify().unwrap();
        assert_eq!(dead_field_stores(&mut f), 1);
        f.verify().unwrap();
        assert!(matches!(f.blocks[0].term, Some(super::super::inst::Terminator::Return { lo: Some(ValueId(2)), .. })), "{f}");
    }
}

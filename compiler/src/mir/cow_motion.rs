//! Fewer in-place copy-on-write checks: an element's ([`MirInst::CowIndex`])
//! or a field's (`Cow` with a field) unique check of a write path.
//!
//! The check is idempotent: once a slot holds an object nothing else
//! shares, checking it again changes nothing until something may share it
//! again or put another object in the slot. So:
//!
//! - [`dedup_cow_checks`] drops a check a block already made on the same
//!   array and index (or object and field, or a word's own unique of a
//!   word a unique made) when nothing in between may do that
//!   (`ps[i].x = ..; ps[i].tags.push(r)` checks `ps` and `ps[i]` once);
//! - [`hoist_cow_checks`] moves a loop's checks whose operands the loop does
//!   not define ahead of it, behind a copy of its test, when nothing in the
//!   loop may do that and every iteration makes them (`g[i][j] = ..` in a
//!   `j` loop checks `g[i]` once per row).
//!
//! What may share an object again or replace one in a slot: a share or a
//! pin, a store of a word that may be an object, a count increment, and
//! any call, native or coroutine step. A check of another place is not
//! one: a copy marks the children of what it copied shared, and an object
//! a check made unique is a child of its holder only, which the write path
//! made unique before it, so no copy reaches it.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use super::func::MirFunc;
use super::inst::{BlockId, MirInst, ValueId};
use super::licm::{LoopInfo, ensure_preheader, every_iteration, guard_hoisted, guard_shape, lay_out_new_blocks, natural_loops};

/// The place a check makes unique: an array and an index, or an object and
/// a field.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Slot {
    Elem(ValueId, ValueId),
    Field(ValueId, u32),
    /// A word's own unique (`Cow` with no field): its dest names an object
    /// nothing else shares.
    Word(ValueId),
}

fn check_slot(inst: &MirInst) -> Option<Slot> {
    match *inst {
        MirInst::CowIndex { array, index, .. } => Some(Slot::Elem(array, index)),
        MirInst::Cow { src, unique: true, field: Some(f), .. } => Some(Slot::Field(src, f)),
        _ => None,
    }
}

/// A word's unique: `Cow` with no field.
fn word_unique(inst: &MirInst) -> Option<ValueId> {
    match *inst {
        MirInst::Cow { src, unique: true, field: None, .. } => Some(src),
        _ => None,
    }
}

/// Whether `inst` may share an object, put another object in a slot, or
/// run code that may (see the module doc). A check itself is not one:
/// the callers handle checks.
fn may_reshare(inst: &MirInst) -> bool {
    match inst {
        MirInst::Const { .. }
        | MirInst::Bin { .. }
        | MirInst::Cmp { .. }
        | MirInst::Select { .. }
        | MirInst::Unary { .. }
        | MirInst::Cast { .. }
        | MirInst::Phi { .. }
        | MirInst::Index { .. }
        | MirInst::LaneIndex { .. }
        | MirInst::ArrayLen { .. }
        | MirInst::ProductLoad { .. }
        | MirInst::MatchPayload { .. }
        | MirInst::LoadStatic { .. }
        | MirInst::HomeLoad { .. }
        | MirInst::GcBarrier { .. }
        | MirInst::Probe { .. }
        | MirInst::String { .. }
        | MirInst::CodePtr { .. }
        | MirInst::StrEq { .. }
        | MirInst::ByteScan { .. }
        | MirInst::KeepAlive { .. }
        | MirInst::ClearWord { .. }
        | MirInst::RcDec { .. }
        | MirInst::Alloc { .. } => false,
        // A number stored or appended names no object.
        MirInst::StoreIndex { scalar, .. } | MirInst::HeapFieldStore { scalar, .. } => !scalar,
        // An append grows its array; the objects in its slots stay. A word
        // that may be an object was shared before it was appended.
        MirInst::ArrayPush { .. } => false,
        _ => true,
    }
}

/// Drop a check of a slot the same block already checked with nothing in
/// between that [`may_reshare`], and read an element a check made unique
/// (`index` of its array and index after it) as the check's dest. A dropped
/// check's dest and its barrier's read as the kept check's: the element,
/// or the object a field check checked in, or the word a unique made.
/// Returns how many went.
pub fn dedup_cow_checks(func: &mut MirFunc) -> usize {
    let mut rename: HashMap<ValueId, ValueId> = HashMap::default();
    let mut dropped = 0;
    for block in &mut func.blocks {
        // Each slot checked, and what its check's dest reads as.
        let mut seen: HashMap<Slot, ValueId> = HashMap::default();
        let mut keep = vec![true; block.insts.len()];
        let mut i = 0;
        while i < block.insts.len() {
            let inst = &block.insts[i];
            let r = |v: ValueId| *rename.get(&v).unwrap_or(&v);
            // What the check makes unique, and what `seen` holds once it ran.
            let found = match (check_slot(inst), word_unique(inst)) {
                // The element is read as the check's own dest, which the
                // count insertion borrows from the array as an `Index` load.
                (Some(Slot::Elem(a, x)), _) => Some((Slot::Elem(r(a), r(x)), Slot::Elem(r(a), r(x)), inst.dest())),
                (Some(Slot::Field(o, f)), _) => Some((Slot::Field(r(o), f), Slot::Field(r(o), f), r(o))),
                // A unique of a word a unique made: the same object.
                (_, Some(w)) => Some((Slot::Word(r(w)), Slot::Word(inst.dest()), inst.dest())),
                _ => None,
            };
            match (found, inst) {
                (Some((slot, ran, out)), _) => {
                    if let Some(&word) = seen.get(&slot) {
                        keep[i] = false;
                        rename.insert(inst.dest(), word);
                        if let Some(MirInst::GcBarrier { dest, object, .. }) = block.insts.get(i + 1)
                            && *object == inst.dest()
                        {
                            keep[i + 1] = false;
                            rename.insert(*dest, word);
                            i += 1;
                        }
                        dropped += 1;
                    } else {
                        // A copy marks the children of what it copied
                        // shared, and what an earlier check made unique is
                        // no child of anything but its holder, which a
                        // write path made unique first: no copy reaches it.
                        seen.insert(ran, out);
                    }
                }
                // The element a check left in the slot.
                (None, MirInst::Index { dest, array, index, .. }) if seen.contains_key(&Slot::Elem(r(*array), r(*index))) => {
                    keep[i] = false;
                    rename.insert(*dest, seen[&Slot::Elem(r(*array), r(*index))]);
                    dropped += 1;
                }
                (None, _) if may_reshare(inst) || matches!(inst, MirInst::Cow { .. }) => seen.clear(),
                (None, _) => {}
            }
            i += 1;
        }
        if keep.iter().any(|k| !k) {
            let mut k = keep.into_iter();
            block.insts.retain(|_| k.next().unwrap_or(true));
        }
    }
    if dropped > 0 {
        rewrite(func, &rename);
    }
    dropped
}

/// Read each renamed value as what it renames to (chains resolved).
fn rewrite(func: &mut MirFunc, rename: &HashMap<ValueId, ValueId>) {
    let get = |mut v: ValueId| {
        while let Some(&w) = rename.get(&v) {
            v = w;
        }
        v
    };
    for block in &mut func.blocks {
        for inst in &mut block.insts {
            inst.rewrite_values(get);
        }
        if let Some(term) = &mut block.term {
            term.rewrite_values(get);
        }
    }
    func.rewrite_debug_slots(get);
}

/// Move the checks of loops that [`may_reshare`] nothing ahead of them
/// (see the module doc). Returns how many moved.
pub fn hoist_cow_checks(func: &mut MirFunc) -> usize {
    let mut total = 0;
    for _ in 0..func.blocks.len().max(4) {
        let mut loops = natural_loops(func);
        loops.sort_by_key(|lp| lp.blocks.len());
        let mut moved = 0;
        for lp in &loops {
            moved = hoist_loop(func, lp);
            if moved > 0 {
                break;
            }
        }
        total += moved;
        if moved == 0 {
            break;
        }
    }
    total
}

fn hoist_loop(func: &mut MirFunc, lp: &LoopInfo) -> usize {
    let mut defined: HashSet<ValueId> = HashSet::default();
    let mut checks: Vec<(BlockId, usize)> = Vec::new();
    for b in func.blocks.iter().filter(|b| lp.blocks.contains(&b.id)) {
        for (i, inst) in b.insts.iter().enumerate() {
            defined.extend(inst.dests());
            if check_slot(inst).is_some() {
                checks.push((b.id, i));
            } else if may_reshare(inst) || matches!(inst, MirInst::Cow { .. } | MirInst::CowPin { .. } | MirInst::CowUnpin { .. }) {
                return 0;
            }
        }
    }
    if checks.is_empty() {
        return 0;
    }
    // In one block, so they move in the order they ran (a path's root
    // first: a copy of it marks the rest shared).
    if checks.iter().any(|&(b, _)| b != checks[0].0) {
        return 0;
    }
    let Some(guard) = guard_shape(func, lp) else {
        return 0;
    };
    let every = every_iteration(func, lp, guard.body);
    // All of them or none: a check left in the loop may copy, which marks
    // the children of what it copied shared.
    for &(b, i) in &checks {
        let inst = &func.block(b).insts[i];
        if !every.contains(&b) || inst.operands().iter().any(|o| defined.contains(o)) {
            return 0;
        }
    }
    // Each check and its barrier, in block order; what read a field
    // check's dests reads the object it checked in. An element check's
    // dest is the element, which the moved code defines.
    let mut rename: HashMap<ValueId, ValueId> = HashMap::default();
    let mut moved: Vec<MirInst> = Vec::new();
    {
        let b = checks[0].0;
        let block = func.block_mut(b);
        let mut out = Vec::with_capacity(block.insts.len());
        let mut insts = std::mem::take(&mut block.insts).into_iter().peekable();
        while let Some(inst) = insts.next() {
            let Some(slot) = check_slot(&inst) else {
                out.push(inst);
                continue;
            };
            let word = match slot {
                Slot::Field(o, _) => Some(o),
                Slot::Elem(..) | Slot::Word(_) => None,
            };
            let dest = inst.dest();
            if let Some(word) = word {
                rename.insert(dest, word);
            }
            moved.push(inst);
            if let Some(MirInst::GcBarrier { object, .. }) = insts.peek()
                && *object == dest
            {
                let barrier = insts.next().expect("peeked");
                if let Some(word) = word {
                    rename.insert(barrier.dest(), word);
                }
                moved.push(barrier);
            }
        }
        func.block_mut(b).insts = out;
    }
    let n = checks.len();
    rewrite(func, &rename);
    let old_len = func.blocks.len();
    let pre = ensure_preheader(func, lp);
    guard_hoisted(func, lp.header, pre, &guard, moved);
    lay_out_new_blocks(func, old_len, pre, lp.header);
    n
}

/// Drop a word's unique check (`Cow` with no field) whose result is only
/// read: what a binding handed to a callee that, inlined, never writes it
/// (`opt.map_or(d, fn (T v) => v.field)`, a payload passed to a lambda).
/// The check copies an object a share marked, so the callee may write its
/// own; with no write through the result, or through any word read out of
/// it, the copy is never needed and the result is its source.
///
/// Every use of the result, and of each word read out of it (a field, an
/// element, a payload) unless that word is a number, must be a read: a
/// load, a length, a compare, arithmetic, a word cast, a scan, a call of a
/// pure function. Anything else (another call, a store, a phi, a return,
/// another check) keeps it. The
/// source's own names (back through casts, barriers and shares to a
/// parameter, a phi or a load) must only be read too: a check may be the
/// copy that lets another name be written in place (`for x in v { v[2] =
/// 99; }` walks a unique copy while the body writes `v`). A share of one
/// of them is a name with checks of its own. Returns how many it dropped.
pub fn drop_read_only_uniques(func: &mut MirFunc) -> usize {
    use super::ty::MirTy;
    let mut uses: HashMap<ValueId, Vec<(usize, usize)>> = HashMap::default();
    let mut term_uses: HashSet<ValueId> = HashSet::default();
    let mut def_at: HashMap<ValueId, (usize, usize)> = HashMap::default();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (ii, inst) in b.insts.iter().enumerate() {
            def_at.insert(inst.dest(), (bi, ii));
            for v in inst.operands() {
                uses.entry(v).or_default().push((bi, ii));
            }
        }
        if let Some(t) = &b.term {
            term_uses.extend(t.uses());
        }
    }
    let scalar = |t: MirTy| matches!(t, MirTy::I64 | MirTy::F64 | MirTy::Bool);
    // Whether every use of `start` (but those at `skip`), and of each word
    // read out of it, only reads; the barriers of `barrier_of` found.
    let only_read = |start: ValueId, skip: &HashSet<(usize, usize)>, barrier_of: Option<ValueId>, barriers: &mut Vec<ValueId>| -> bool {
        let mut work = vec![start];
        let mut seen: HashSet<ValueId> = HashSet::from_iter([start]);
        while let Some(v) = work.pop() {
            if term_uses.contains(&v) {
                return false;
            }
            for &at in uses.get(&v).map(Vec::as_slice).unwrap_or(&[]) {
                if skip.contains(&at) {
                    continue;
                }
                let user = &func.blocks[at.0].insts[at.1];
                let derived = match user {
                    MirInst::GcBarrier { dest: d, object, .. } if *object == v && Some(v) == barrier_of => {
                        barriers.push(*d);
                        Some(*d)
                    }
                    MirInst::Cast { dest: d, kind: super::inst::MirCastKind::Word, .. } => Some(*d),
                    MirInst::ProductLoad { dest: d, object, .. } if *object == v => Some(*d),
                    MirInst::MatchPayload { dest: d, scrutinee, .. } if *scrutinee == v => Some(*d),
                    MirInst::Index { dest: d, array, index, .. } if *array == v && *index != v => Some(*d),
                    MirInst::ArrayLen { .. } | MirInst::StrEq { .. } | MirInst::Cmp { .. } | MirInst::Unary { .. } => None,
                    // A pure function writes nothing its caller sees: its
                    // arguments are only read (`v.len()` on a lambda's
                    // parameter that is not inlined).
                    MirInst::Call { dest: d, dest_hi: None, .. } if func.pure_calls.contains(d) => None,
                    // The end of a name, and counts: no write to the object.
                    MirInst::ClearWord { .. } | MirInst::RcInc { .. } | MirInst::RcDec { .. } | MirInst::HomeStore { .. } => None,
                    // A share of the source has its own checks. A share of
                    // the result (even through a barrier or cast) can feed
                    // a write protected by this very unique.
                    MirInst::Cow { unique: false, field: None, .. } if barrier_of.is_none() => None,
                    _ => return false,
                };
                if let Some(d) = derived
                    && (!scalar(func.ty(d)) || matches!(user, MirInst::GcBarrier { .. } | MirInst::Cast { .. }))
                    && seen.insert(d)
                {
                    work.push(d);
                }
            }
        }
        true
    };
    let mut drop: Vec<(ValueId, ValueId, Vec<ValueId>)> = Vec::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (ii, inst) in b.insts.iter().enumerate() {
            let MirInst::Cow { dest, src, unique: true, field: None } = *inst else { continue };
            let mut barriers = Vec::new();
            if !only_read(dest, &HashSet::default(), Some(dest), &mut barriers) {
                continue;
            }
            // The source's names, back to where it was made or loaded:
            // each link's definition is no use of the name before it.
            let mut skip: HashSet<(usize, usize)> = HashSet::from_iter([(bi, ii)]);
            let mut chain = vec![src];
            let mut v = src;
            while let Some(&at) = def_at.get(&v) {
                let prev = match &func.blocks[at.0].insts[at.1] {
                    MirInst::GcBarrier { object, .. } => *object,
                    MirInst::Cast { src, kind: super::inst::MirCastKind::Word, .. } => *src,
                    MirInst::Cow { src, unique: false, field: None, .. } => *src,
                    _ => break,
                };
                skip.insert(at);
                chain.push(prev);
                v = prev;
            }
            if chain.iter().all(|&c| only_read(c, &skip, None, &mut Vec::new())) {
                drop.push((dest, src, barriers));
            }
        }
    }
    if drop.is_empty() {
        return 0;
    }
    let mut subst: HashMap<ValueId, ValueId> = HashMap::default();
    let mut gone: HashSet<ValueId> = HashSet::default();
    for (dest, src, barriers) in &drop {
        subst.insert(*dest, *src);
        gone.insert(*dest);
        for &d in barriers {
            subst.insert(d, *src);
            gone.insert(d);
        }
    }
    for b in &mut func.blocks {
        b.insts.retain(|i| !gone.contains(&i.dest()));
    }
    func.replace_uses(&subst);
    drop.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `f(v0: array, v1: n, v10: i)`: a counted loop on `v4` whose body is
    /// `body`, where `v13` is an element read that is an object.
    fn looped(body: &str) -> MirFunc {
        let src = format!(
            r#"
func @f(v0: heapref, v1: i64, v10: i64) -> i64 {{
bb0:
    v2 = iconst.i64 0
    v3 = iconst.i64 1
    jump bb1
bb1:
    v4 = phi.i64 [bb0: v2, bb2: v8]
    v9 = icmp.slt v4, v1
    brif v9, bb2, bb3
bb2:
{body}
    v8 = iadd v4, v3
    jump bb1
bb3:
    return v2
}}
"#
        );
        let mut f = crate::mir::parse_func(&src).expect(&src);
        if let Some(t) = f.types.get_mut(13) {
            *t = crate::mir::ty::MirTy::HeapRef;
        }
        let stores: Vec<(ValueId, ValueId)> = f
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|i| match i {
                MirInst::StoreIndex { dest, value, .. } | MirInst::Cow { dest, src: value, .. } => Some((*dest, *value)),
                _ => None,
            })
            .collect();
        for (dest, value) in stores {
            f.types[dest.index()] = f.types[value.index()];
        }
        f.verify().unwrap();
        f
    }

    fn checks_in(f: &MirFunc, b: BlockId) -> usize {
        f.block(b).insts.iter().filter(|i| check_slot(i).is_some()).count()
    }

    #[test]
    fn a_row_check_leaves_a_loop_that_stores_numbers() {
        let mut f = looped(
            "    v11 = cow.unique_index v0, v10\n    v12 = gcbarrier.safepoint v11\n    v13 = index.u v0, v10\n    v14 = storeindex.num v13, v4, v4",
        );
        assert_eq!(hoist_cow_checks(&mut f), 1);
        f.verify().unwrap();
        assert_eq!(checks_in(&f, BlockId(2)), 0, "{f}");
        assert_eq!(f.blocks.iter().map(|b| checks_in(&f, b.id)).sum::<usize>(), 1, "{f}");
    }

    #[test]
    fn a_check_on_the_loop_index_stays() {
        let mut f = looped("    v11 = cow.unique_index v0, v4\n    v12 = gcbarrier.safepoint v11");
        assert_eq!(hoist_cow_checks(&mut f), 0);
    }

    #[test]
    fn a_check_stays_where_the_loop_shares() {
        let mut f = looped(
            "    v11 = cow.unique_index v0, v10\n    v12 = gcbarrier.safepoint v11\n    v13 = index.u v0, v10\n    v14 = cow.share v13\n    v15 = gcbarrier.safepoint v14",
        );
        assert_eq!(hoist_cow_checks(&mut f), 0);
        let mut f = looped(
            "    v11 = cow.unique_index v0, v10\n    v12 = gcbarrier.safepoint v11\n    v13 = index.u v0, v10\n    v14 = storeindex v0, v4, v13",
        );
        assert_eq!(hoist_cow_checks(&mut f), 0);
    }

    #[test]
    fn a_block_checks_a_slot_once() {
        let mut f = looped(
            "    v11 = cow.unique_index v0, v4\n    v12 = gcbarrier.safepoint v11\n    v13 = index.u v0, v4\n    v14 = storeindex.num v13, v4, v4\n    v15 = cow.unique_index v0, v4\n    v16 = gcbarrier.safepoint v15",
        );
        // The second check, and the element's load: it reads as the check.
        assert_eq!(dedup_cow_checks(&mut f), 2);
        f.verify().unwrap();
        assert_eq!(checks_in(&f, BlockId(2)), 1);
        let loads = |f: &MirFunc| f.block(BlockId(2)).insts.iter().filter(|i| matches!(i, MirInst::Index { .. })).count();
        assert_eq!(loads(&f), 0, "{f}");
        // A share in between: the second check stays, and so does a load
        // after it.
        let mut f = looped(
            "    v11 = cow.unique_index v0, v4\n    v12 = gcbarrier.safepoint v11\n    v13 = index.u v0, v4\n    v14 = cow.share v13\n    v15 = cow.unique_index v0, v4\n    v16 = gcbarrier.safepoint v15",
        );
        assert_eq!(dedup_cow_checks(&mut f), 1);
        assert_eq!(checks_in(&f, BlockId(2)), 2);
        // A store of an object word in between: the load reads the slot.
        let mut f = looped(
            "    v11 = cow.unique_index v0, v4\n    v12 = gcbarrier.safepoint v11\n    v14 = storeindex v0, v4, v0\n    v13 = index.u v0, v4",
        );
        assert_eq!(dedup_cow_checks(&mut f), 0);
        assert_eq!(loads(&f), 1);
    }

    /// `ps[i].tags.push(a); ps[i].tags.push(b)`: a check of another place,
    /// or the root's own unique again, in between keeps the first check.
    #[test]
    fn a_check_outlives_another_place_s_check() {
        let mut f = looped(
            "    v11 = cow.unique_index v0, v4\n    v12 = gcbarrier.safepoint v11\n    v15 = cow.unique_index v0, v10\n    v16 = gcbarrier.safepoint v15\n    v17 = cow.unique_index v0, v4\n    v18 = gcbarrier.safepoint v17",
        );
        assert_eq!(dedup_cow_checks(&mut f), 1);
        f.verify().unwrap();
        assert_eq!(checks_in(&f, BlockId(2)), 2);
        let mut f = looped(
            "    v11 = cow.unique v0\n    v12 = gcbarrier.safepoint v11\n    v15 = cow.unique_index v11, v4\n    v16 = gcbarrier.safepoint v15\n    v17 = cow.unique v11\n    v18 = gcbarrier.safepoint v17\n    v19 = cow.unique_index v17, v4\n    v20 = gcbarrier.safepoint v19",
        );
        assert_eq!(dedup_cow_checks(&mut f), 2, "{f}");
        f.verify().unwrap();
        assert_eq!(checks_in(&f, BlockId(2)), 1, "{f}");
        // The root's unique of a word no unique made stays.
        let mut f = looped("    v11 = cow.unique v0\n    v12 = gcbarrier.safepoint v11\n    v17 = cow.unique v0\n    v18 = gcbarrier.safepoint v17");
        assert_eq!(dedup_cow_checks(&mut f), 0);
    }

    fn body(src: &str) -> MirFunc {
        crate::mir::parse_func(src).expect(src)
    }

    /// A payload's unique whose result only has a field read is its source.
    #[test]
    fn read_only_unique_dropped() {
        let mut f = body(
            "func @f(v0: heapref) -> i64 {\nbb0:\n    v1 = cow.share v0\n    v2 = cow.unique v0\n    v3 = gcbarrier.safepoint v2\n    v4 = productload v3, 0\n    return v4\n}\n",
        );
        assert_eq!(drop_read_only_uniques(&mut f), 1);
        let uniques = f.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i, MirInst::Cow { unique: true, .. })).count();
        assert_eq!(uniques, 0);
    }

    /// A payload's unique passed to a call stays, unless the call is of a
    /// pure function, which only reads it (#3294).
    #[test]
    fn unique_read_by_a_pure_call_dropped() {
        let src = "func @f(v0: heapref) -> i64 {\nbb0:\n    v1 = cow.share v0\n    v2 = cow.unique v0\n    v3 = gcbarrier.safepoint v2\n    v4 = call.i64 7 v3\n    return v4\n}\n";
        let mut impure = body(src);
        assert_eq!(drop_read_only_uniques(&mut impure), 0);
        let mut pure = body(src);
        pure.pure_calls.insert(ValueId(4));
        assert_eq!(drop_read_only_uniques(&mut pure), 1);
        pure.verify().unwrap();
        let call_arg = pure.blocks.iter().flat_map(|b| &b.insts).find_map(|i| match i {
            MirInst::Call { args, .. } => Some(args[0]),
            _ => None,
        });
        assert_eq!(call_arg, Some(ValueId(0)), "{pure}");
    }

    /// A unique whose result is stored into, or whose source is written
    /// after it, stays: it is the copy one of the two names writes.
    #[test]
    fn written_unique_kept() {
        let mut stored = body(
            "func @f(v0: heapref, v1: i64) -> i64 {\nbb0:\n    v2 = cow.unique v0\n    v3 = gcbarrier.safepoint v2\n    v4 = storeindex.num v3, v1, v1\n    return v1\n}\n",
        );
        assert_eq!(drop_read_only_uniques(&mut stored), 0);
        let mut source_written = body(
            "func @f(v0: heapref, v1: i64) -> i64 {\nbb0:\n    v2 = cow.share v0\n    v3 = gcbarrier.safepoint v2\n    v4 = cow.unique v3\n    v5 = gcbarrier.safepoint v4\n    v6 = index v5, v1\n    v7 = storeindex.num v0, v1, v1\n    return v6\n}\n",
        );
        assert_eq!(drop_read_only_uniques(&mut source_written), 0);
    }
}

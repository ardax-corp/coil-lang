//! Fold text that is known at package time, before strict lowering.
//!
//! A `main` that returns `Result` reports an `Err` with a panic whose
//! message the compiler builds by concatenation, from the error's `Show`
//! text. When the error is a literal that reaches the test through an
//! optional join, the whole message is a constant: thread the join to
//! its two edges, fold identity calls and concatenations of literals, and
//! leave a literal panic, which the strict profile reports with its
//! location. Every step is an ordinary constant fold, so any other body
//! keeps its meaning.
use super::*;
use MirInst::*;
use std::collections::BTreeMap;

/// The labels of bodies that, given a string, return the same text: the
/// parameter itself, or its `stringify` (a `Show` of `string`).
pub fn identities(bodies: &[NativeBody]) -> BTreeSet<u32> {
    bodies
        .iter()
        .filter(|b| {
            let f = &b.mir;
            let ([p], [block]) = (f.params.as_slice(), f.blocks.as_slice()) else {
                return false;
            };
            let Some(Terminator::Return { lo: Some(out), hi: None, more }) = &block.term else {
                return false;
            };
            let same = match block.insts.as_slice() {
                [] => out == p,
                [Stringify { dest, src, tag: None }] => src == p && out == dest,
                [
                    Stringify { dest, src, tag: None },
                    GcBarrier { dest: kept, object, .. },
                ] => src == p && object == dest && out == kept,
                _ => false,
            };
            same && more.is_empty() && f.cleanup.is_none()
        })
        .filter_map(|b| b.entry.map(|l| l.0))
        .collect()
}

/// Fold `f` in place; new literals are appended to `strings`.
pub fn fold(f: &mut MirFunc, identities: &BTreeSet<u32>, strings: &mut Vec<std::string::String>) {
    while thread(f) {}
    loop {
        let mut changed = false;
        let mut literal = BTreeMap::new();
        for b in &f.blocks {
            for i in &b.insts {
                if let String { dest, idx } = i {
                    literal.insert(*dest, *idx);
                }
            }
        }
        let mut subst = std::collections::HashMap::new();
        for b in f.blocks.iter_mut().filter(|b| failing(b)) {
            for i in &mut b.insts {
                match i {
                    Call {
                        dest,
                        dest_hi: None,
                        dest_more,
                        target,
                        args,
                        ..
                    } if dest_more.is_empty()
                        && identities.contains(&target.0)
                        && let [arg] = args.as_slice()
                        && let Some(&idx) = literal.get(arg) =>
                    {
                        *i = String { dest: *dest, idx };
                        changed = true;
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        args,
                        ..
                    } if let [a, b] = args.as_slice()
                        && let (Some(&a), Some(&b)) = (literal.get(a), literal.get(b))
                        && let (Some(a), Some(b)) = (strings.get(a as usize), strings.get(b as usize)) =>
                    {
                        let dest = *dest;
                        if !text::host(i, "string_concat") {
                            continue;
                        }
                        let idx = u32::try_from(strings.len()).ok();
                        let Some(idx) = idx else { continue };
                        let joined = format!("{a}{b}");
                        strings.push(joined);
                        *i = String { dest, idx };
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
        // `word.heapref.niche_opt (word.niche_opt.heapref x)` is `x`.
        let defs: BTreeMap<_, _> = f
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|i| match i {
                Cast { dest, kind: MirCastKind::Word, to: MirTy::NicheOpt, src } => Some((*dest, *src)),
                _ => None,
            })
            .collect();
        for b in f.blocks.iter().filter(|b| failing(b)) {
            for i in &b.insts {
                if let Cast { dest, kind: MirCastKind::Word, to: MirTy::HeapRef, src } = i
                    && let Some(&x) = defs.get(src)
                    && f.types[x.index()] == MirTy::HeapRef
                {
                    subst.insert(*dest, x);
                }
            }
        }
        if !subst.is_empty() {
            for b in &mut f.blocks {
                b.insts.retain(|i| !subst.contains_key(&i.dest()));
            }
            f.replace_uses(&subst);
            changed = true;
        }
        changed |= sweep(f);
        if !changed {
            break;
        }
    }
}

/// A block that ends the program: a panic's report.
fn failing(b: &MirBlock) -> bool {
    matches!(b.term, Some(Terminator::Unreachable))
}

/// Drop pure definitions nothing reads, in failing blocks.
fn sweep(f: &mut MirFunc) -> bool {
    sweep_in(f, &|b| failing(b))
}

/// Drop pure definitions nothing reads, in the blocks `only` accepts.
fn sweep_in(f: &mut MirFunc, only: &dyn Fn(&MirBlock) -> bool) -> bool {
    let mut changed = false;
    loop {
        let mut used = vec![0usize; f.types.len()];
        for b in &f.blocks {
            for i in &b.insts {
                for v in i.operands() {
                    used[v.index()] += 1;
                }
            }
            if let Some(t) = &b.term {
                for v in t.uses() {
                    used[v.index()] += 1;
                }
            }
        }
        let mut removed = false;
        for b in f.blocks.iter_mut().filter(|b| only(b)) {
            b.insts.retain(|i| {
                let pure = matches!(i, String { .. } | Cast { .. } | Const { .. } | Phi { .. } | Unary { .. });
                let keep = !pure || used[i.dest().index()] > 0;
                removed |= !keep;
                keep
            });
        }
        if !removed {
            return changed;
        }
        changed = true;
    }
}

/// One optional join whose only reader is its own presence test: send
/// each predecessor straight to the edge its constant shape takes.
fn thread(f: &mut MirFunc) -> bool {
    let preds = f.preds();
    for b in &f.blocks {
        let [
            Phi {
                dest: join,
                ty: MirTy::NicheOpt,
                args,
            },
            Unary {
                dest: test,
                op: MirUnaryOp::Not,
                src,
            },
        ] = b.insts.as_slice()
        else {
            continue;
        };
        let Some(Terminator::Br {
            cond,
            taken: none,
            not_taken: some,
        }) = b.term
        else {
            continue;
        };
        if src != join || cond != *test || none == b.id || some == b.id {
            continue;
        }
        // Only an edge that fails (a result `main`'s Err report) changes:
        // every other shape stays as the strict lowering expects it.
        if preds[none.index()].len() != 1 || preds[some.index()].len() != 1 || !failing(&f.blocks[some.index()]) {
            continue;
        }
        // The join is read only by the test and by casts at the head of
        // the present edge.
        let present = &f.blocks[some.index()];
        let mut casts = Vec::new();
        let mut reads = 0;
        for other in &f.blocks {
            for i in &other.insts {
                let n = i.operands().iter().filter(|v| *v == join).count();
                if n == 0 {
                    continue;
                }
                reads += n;
                match i {
                    Unary { dest, .. } if dest == test => {}
                    Cast { dest, kind: MirCastKind::Word, to: MirTy::HeapRef, .. } if other.id == some => {
                        casts.push(*dest)
                    }
                    _ => reads = usize::MAX / 2,
                }
            }
            if other.term.as_ref().is_some_and(|t| t.uses().any(|v| v == *join)) {
                reads = usize::MAX / 2;
            }
        }
        if reads != casts.len() + 1 || present.insts.iter().any(|i| matches!(i, Phi { .. })) {
            continue;
        }
        if f.blocks[none.index()].insts.iter().any(|i| matches!(i, Phi { .. })) {
            continue;
        }
        // Classify each incoming value: a heap word made optional, or zero.
        let mut edges = Vec::new();
        for &(pred, v) in args {
            let Some(MirInst::Cast { kind: MirCastKind::Word, to: MirTy::NicheOpt, src, .. }) = f.def_inst(v) else {
                break;
            };
            let payload = match f.types[src.index()] {
                MirTy::HeapRef => Some(*src),
                MirTy::I64 if f.const_i64(*src) == Some(0) => None,
                _ => break,
            };
            if !matches!(f.blocks[pred.index()].term, Some(Terminator::Jump { dest }) if dest == b.id) {
                break;
            }
            edges.push((pred, payload));
        }
        if edges.len() != args.len() || preds[b.id.index()].len() != args.len() {
            continue;
        }
        let (block, join) = (b.id, *join);
        let payloads: Vec<_> = edges.iter().filter_map(|&(p, x)| Some((p, x?))).collect();
        let value = match payloads.as_slice() {
            [] => None,
            [(_, x)] => Some(*x),
            _ => {
                let dest = ValueId(f.types.len() as u32);
                f.types.push(MirTy::HeapRef);
                f.blocks[some.index()].insts.insert(
                    0,
                    Phi {
                        dest,
                        ty: MirTy::HeapRef,
                        args: payloads.clone(),
                    },
                );
                Some(dest)
            }
        };
        for &(pred, x) in &edges {
            f.blocks[pred.index()].term = Some(Terminator::Jump {
                dest: if x.is_some() { some } else { none },
            });
        }
        let mut subst = std::collections::HashMap::new();
        if let Some(value) = value {
            for c in casts {
                subst.insert(c, value);
            }
        }
        f.blocks[some.index()].insts.retain(|i| !subst.contains_key(&i.dest()));
        let _ = join;
        f.replace_uses(&subst);
        if payloads.len() > 1 {
            split_exit(f, some);
        }
        // The optional words the join took are dead in their blocks now.
        let sources: BTreeSet<_> = edges.iter().map(|&(pred, _)| pred).collect();
        if let Some(Phi { args, .. }) = f.blocks[block.index()].insts.first_mut() {
            args.clear();
        }
        sweep_in(f, &|b| sources.contains(&b.id) || b.id == block);
        // The test block has no predecessor left.
        let mut layout = Vec::new();
        let mut seen = vec![false; f.blocks.len()];
        let mut stack = vec![f.entry];
        while let Some(x) = stack.pop() {
            if std::mem::replace(&mut seen[x.index()], true) {
                continue;
            }
            stack.extend(f.blocks[x.index()].term.iter().flat_map(|t| t.successors()));
        }
        for (i, s) in seen.iter().enumerate() {
            if *s && i != block.index() {
                layout.push(BlockId(i as u32));
            }
        }
        f.relayout(&layout);
        return true;
    }
    false
}

/// A body that always returns the absent optional (`Ok(())` of a result
/// `main`), where no caller reads the result, returns a plain zero word
/// instead: a unit return, which needs no optional ABI. `roots` are
/// entered from outside with their result unread (the program's `main`).
pub fn discarded_results(bodies: &mut [NativeBody], roots: &[u32]) {
    // Every name of a label, against its calls whose result is unused.
    let mut named = BTreeMap::<u32, usize>::new();
    let mut discarded = BTreeMap::<u32, usize>::new();
    for body in bodies.iter() {
        let f = &body.mir;
        for target in f.code_targets() {
            *named.entry(target.0).or_default() += 1;
        }
        let mut used = vec![0usize; f.types.len()];
        for b in &f.blocks {
            for i in &b.insts {
                for v in i.operands() {
                    used[v.index()] += 1;
                }
            }
            for v in b.term.iter().flat_map(|t| t.uses()) {
                used[v.index()] += 1;
            }
        }
        for i in f.blocks.iter().flat_map(|b| &b.insts) {
            if let Call { dest, dest_hi: None, dest_more, target, .. } = i
                && dest_more.is_empty()
                && used[dest.index()] == 0
            {
                *discarded.entry(target.0).or_default() += 1;
            }
        }
    }
    for &root in roots {
        if let std::collections::btree_map::Entry::Vacant(entry) = named.entry(root) {
            entry.insert(0);
            discarded.insert(root, 0);
        }
    }
    let mut retyped = BTreeSet::new();
    for body in bodies.iter_mut() {
        let Some(label) = body.entry else { continue };
        let f = &mut body.mir;
        if f.ret_ty != Some(MirTy::NicheOpt)
            || !named.get(&label.0).is_some_and(|n| discarded.get(&label.0) == Some(n))
        {
            continue;
        }
        let mut zeros = Vec::new();
        let all = f.blocks.iter().all(|b| match &b.term {
            Some(Terminator::Return { lo: Some(v), hi: None, more }) if more.is_empty() => {
                match f.def_inst(*v) {
                    Some(Cast { kind: MirCastKind::Word, to: MirTy::NicheOpt, src, .. })
                        if f.const_i64(*src) == Some(0) =>
                    {
                        zeros.push((b.id, *v, *src));
                        true
                    }
                    _ => false,
                }
            }
            Some(Terminator::Return { .. }) => false,
            _ => true,
        });
        if !all {
            continue;
        }
        for (b, optional, zero) in zeros {
            let block = &mut f.blocks[b.index()];
            if let Some(Terminator::Return { lo, .. }) = &mut block.term {
                *lo = Some(zero);
            }
            // The optional word was made only to be returned.
            let read = block.insts.iter().any(|i| i.operands().contains(&optional));
            if !read {
                block.insts.retain(|i| i.dest() != optional);
            }
        }
        f.ret_ty = Some(MirTy::I64);
        retyped.insert(label.0);
    }
    for body in bodies.iter_mut() {
        let f = &mut body.mir;
        for b in &mut f.blocks {
            for i in &mut b.insts {
                if let Call { dest, dest_hi: None, target, .. } = i
                    && retyped.contains(&target.0)
                {
                    f.types[dest.index()] = MirTy::I64;
                }
            }
        }
    }
}

/// A failing exit (it ends in `unreachable`) that starts with a join of
/// heap words gets one copy per incoming edge, each with its own constant
/// payload, so the message on every edge can fold.
fn split_exit(f: &mut MirFunc, exit: BlockId) {
    let block = &f.blocks[exit.index()];
    let Some(Phi { dest: join, args, .. }) = block.insts.first() else {
        return;
    };
    if !matches!(block.term, Some(Terminator::Unreachable)) || block.insts[1..].iter().any(|i| matches!(i, Phi { .. })) {
        return;
    }
    let (join, args, insts) = (*join, args.clone(), block.insts[1..].to_vec());
    for (pred, payload) in args {
        let id = BlockId(f.blocks.len() as u32);
        let mut map = std::collections::HashMap::new();
        map.insert(join, payload);
        let mut copy = Vec::new();
        for inst in &insts {
            let mut inst = inst.clone();
            inst.rewrite_values(|v| map.get(&v).copied().unwrap_or(v));
            inst.rewrite_dests(|v| {
                let fresh = ValueId(f.types.len() as u32);
                f.types.push(f.types[v.index()]);
                if let Some(&loc) = f.op_locs.get(&v) {
                    f.op_locs.insert(fresh, loc);
                }
                if let Some(&loc) = f.value_locs.get(&v) {
                    f.value_locs.insert(fresh, loc);
                }
                map.insert(v, fresh);
                fresh
            });
            copy.push(inst);
        }
        let mut new = MirBlock::new(id);
        new.insts = copy;
        new.term = Some(Terminator::Unreachable);
        if let Some(&loc) = f.term_locs.get(&exit) {
            f.term_locs.insert(id, loc);
        }
        f.blocks.push(new);
        if let Some(Terminator::Jump { dest }) = &mut f.blocks[pred.index()].term {
            *dest = id;
        }
    }
}

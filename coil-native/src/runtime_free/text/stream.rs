//! Synchronous local readers. Only the open-success edge introduces a
//! descriptor. Loop joins rename the same live handle and buffer.
use super::*;

#[derive(Default)]
pub(super) struct Plan {
    pub open: Option<ValueId>,
    pub handles: BTreeSet<ValueId>,
    pub values: BTreeSet<ValueId>,
    pub errors: BTreeSet<ValueId>,
    pub failed: Option<BlockId>,
}

pub(super) fn needed(f: &MirFunc) -> bool {
    f.blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|i| host(i, "read"))
}

// Follow the loan through direct calls. Prove every reachable formal
// before the next refill. The body still undergoes ordinary typed
// lowering, including bounds checks and the recursion gate.
fn observes(
    target: Label,
    args: &[ValueId],
    data: ValueId,
    bodies: &[NativeBody],
    reason: &mut &'static str,
) -> Option<()> {
    *reason = "aliased buffer argument";
    if args.iter().filter(|&&x| x == data).count() != 1 {
        return None;
    }
    let mut pending = vec![(target, args.len(), args.iter().position(|&v| v == data)?)];
    let mut visited = BTreeSet::new();
    while let Some((target, arity, pos)) = pending.pop() {
        if !visited.insert((target.0, arity, pos)) {
            continue;
        }
        *reason = "buffer loan to a helper with an unsupported return or cleanup pad";
        let callee = &bodies.iter().find(|b| b.entry == Some(target))?.mir;
        if callee.params.len() != arity
            || callee.cleanup.is_some()
            || callee.ret_hi_ty.is_some()
            || !callee.ret_more_tys.is_empty()
            || !matches!(callee.ret_ty, Some(MirTy::I64 | MirTy::Bool) | None)
        {
            return None;
        }
        let input = *callee.params.get(pos)?;
        *reason = "buffer alias, mutation or escape in helper";
        if callee.ty(input) != MirTy::HeapRef
            || !observes_only(callee, BTreeSet::from([input]), Some(&mut pending))
        {
            return None;
        }
    }
    Some(())
}

pub(super) fn plan(
    f: &mut MirFunc,
    bodies: &[NativeBody],
    strings: &[Text],
    reason: &mut &'static str,
) -> Option<Plan> {
    let mut p = Plan::default();
    if !needed(f) {
        return Some(p);
    }
    let mut uses = vec![0; f.types.len()];
    for b in &f.blocks {
        for v in b
            .insts
            .iter()
            .flat_map(|i| i.operands())
            .chain(b.term.as_ref()?.uses())
        {
            uses[v.index()] += 1;
        }
    }
    let entry = &f.blocks[f.entry.index()];
    let [
        ..,
        String { dest: mode, idx },
        open @ HostInvoke {
            dest,
            args,
            layout: 2,
            dest_hi: None,
            ..
        },
        Const {
            dest: one,
            c: MirConst::I64(1),
        },
        Bin {
            dest: bit,
            op: MirBinOp::BitAnd,
            lhs,
            rhs,
            ..
        },
        Const {
            dest: zero,
            c: MirConst::I64(0),
        },
        Cmp {
            dest: test,
            op: MirCmpOp::Ne,
            lhs: x,
            rhs: y,
            ..
        },
    ] = entry.insts.as_slice()
    else {
        return None;
    };
    let Some(Terminator::Br {
        cond,
        taken: fail,
        not_taken: ok,
    }) = entry.term
    else {
        return None;
    };
    if !host(open, "open")
        || args.len() != 2
        || args[1] != *mode
        || strings.get(*idx as usize)?.as_str() != "r"
        || (dest, one, bit, zero, *test) != (lhs, rhs, x, y, cond)
        || fail == ok
        || !matches!(uses[dest.index()], 2 | 3)
        || [mode, one, bit, zero, test]
            .iter()
            .any(|v| uses[v.index()] != 1)
    {
        return None;
    }
    let Some(Cast {
        dest: fd,
        src,
        to: MirTy::HeapRef,
        kind: MirCastKind::Word,
    }) = f.blocks[ok.index()].insts.first()
    else {
        return None;
    };
    if src != dest {
        return None;
    }
    p.open = Some(*dest);
    // A wildcard Err arm consumes no payload. Still emit its original
    // control-flow edge so user cleanup and error translation run.
    p.failed = (uses[dest.index()] == 3).then_some(fail);
    *reason = "read or EOF result";
    p.handles.insert(*fd);
    let mut buffers = BTreeSet::new();
    let mut results = BTreeMap::new();
    let mut options = BTreeMap::new();
    for b in &f.blocks {
        for i in &b.insts {
            if host(i, "read") {
                let HostInvoke {
                    dest,
                    args,
                    layout: 40,
                    dest_hi: None,
                    ..
                } = i
                else {
                    return None;
                };
                let [_, buf] = args.as_slice() else {
                    return None;
                };
                buffers.insert(*buf);
                let Some(Terminator::JumpIfMatch {
                    scrutinee,
                    tag: 0,
                    ref payloads,
                    taken,
                    not_taken,
                }) = b.term
                else {
                    return None;
                };
                if scrutinee != *dest || !matches!(uses[dest.index()], 2 | 3) || taken == not_taken
                {
                    return None;
                }
                let [value] = payloads.as_slice() else {
                    return None;
                };
                let Some(MatchPayload {
                    dest: v,
                    scrutinee: s,
                    index: 0,
                }) = b.insts.last()
                else {
                    return None;
                };
                if v != value || *s != scrutinee {
                    return None;
                }
                if uses[dest.index()] == 3 {
                    let Some(MatchPayload {
                        dest: e,
                        scrutinee: s,
                        index: 0,
                    }) = f.blocks[not_taken.index()].insts.first()
                    else {
                        return None;
                    };
                    if *s != scrutinee || uses[e.index()] != 1 {
                        return None;
                    }
                    p.errors.insert(*e);
                }
                p.values.insert(*value);
                results.insert(b.id, scrutinee);
                let next = &f.blocks[taken.index()];
                let Some(Terminator::JumpIfMatch {
                    scrutinee: s,
                    tag: 1,
                    payloads: ref fields,
                    ..
                }) = next.term
                else {
                    return None;
                };
                let [
                    MatchPayload {
                        dest: k,
                        scrutinee: t,
                        index: 0,
                    },
                ] = next.insts.as_slice()
                else {
                    return None;
                };
                if s != *value || s != *t || fields.as_slice() != [*k] || uses[value.index()] != 2 {
                    return None;
                }
                p.values.insert(*k);
                options.insert(taken, s);
            }
        }
    }
    // Prove an isolated byte backing. No argument, copy, store, return
    // or helper can retain an alias while the next read overwrites it.
    loop {
        let before = (p.handles.len(), buffers.len());
        for i in f.blocks.iter().flat_map(|b| &b.insts) {
            if let Phi { dest, args, .. } = i {
                if args.iter().any(|(_, v)| p.handles.contains(v)) {
                    p.handles.insert(*dest);
                }
                if buffers.contains(dest) {
                    buffers.extend(args.iter().map(|(_, v)| *v));
                }
            }
            if buffers.contains(&i.dest()) {
                match i {
                    GcBarrier { object, .. } => {
                        buffers.insert(*object);
                    }
                    ArrayPush { array, .. } => {
                        buffers.insert(*array);
                    }
                    _ => (),
                }
            }
        }
        if before == (p.handles.len(), buffers.len()) {
            break;
        }
    }
    *reason = "descriptor flow or close";
    let mut roots = 0;
    let mut state = BTreeMap::new();
    let mut work = vec![(f.entry, false)];
    while let Some((id, mut live)) = work.pop() {
        if let Some(prev) = state.insert(id, live) {
            if prev != live {
                return None;
            }
            continue;
        }
        let b = &f.blocks[id.index()];
        for i in &b.insts {
            *reason = "buffer allocation";
            if buffers.contains(&i.dest()) {
                match i {
                    Call { target, .. } if capacity_view(*target, bodies, common::WORD_BYTE) => {
                        roots += 1
                    }
                    Phi { .. } | GcBarrier { .. } | ArrayPush { .. } => (),
                    _ => return None,
                }
            }
            for v in i.operands() {
                *reason = "descriptor use";
                if p.handles.contains(&v) {
                    match i {
                        Phi { args, .. }
                            if live && args.iter().all(|(_, a)| p.handles.contains(a)) => {}
                        HostInvoke { args, .. } if live && host(i, "read") && args[0] == v => (),
                        HostInvoke {
                            dest,
                            args,
                            layout: 1,
                            ..
                        } if live
                            && host(i, "close")
                            && args.as_slice() == [v]
                            && uses[dest.index()] == 0 =>
                        {
                            live = false
                        }
                        FreeEarly { dest, .. } | ClearWord { dest, .. }
                            if uses[dest.index()] == 0 => {}
                        _ => return None,
                    }
                } else if buffers.contains(&v) {
                    *reason = "buffer escape or mutation";
                    match i {
                        Index { array, .. } | ArrayLen { array, .. } if *array == v => (),
                        Call { target, args, .. } => observes(*target, args, v, bodies, reason)?,
                        Phi { .. } | GcBarrier { .. } | ArrayPush { .. }
                            if buffers.contains(&i.dest()) => {}
                        HostInvoke { args, .. }
                            if host(i, "read") && p.handles.contains(&args[0]) && live => {}
                        FreeEarly { dest, .. } | ClearWord { dest, .. }
                            if uses[dest.index()] == 0 => {}
                        _ => return None,
                    }
                }
            }
        }
        *reason = "descriptor flow or close";
        let term = b.term.as_ref()?;
        if term
            .uses()
            .any(|v| p.handles.contains(&v) || buffers.contains(&v))
            || live && matches!(term, Terminator::Return { .. })
        {
            return None;
        }
        for next in term.successors() {
            if next == f.entry || (next == ok || next == fail) && id != f.entry {
                return None;
            }
            work.push((next, live || next == ok));
        }
    }
    *reason = "allocation count or unreachable block";
    if roots != 1 || state.len() != f.blocks.len() {
        return None;
    }
    for b in &mut f.blocks {
        // The descriptor is closed on every returning path. Its verified
        // dead reference markers must not obscure terminal result moves.
        b.insts.retain(
            |i| !matches!(i, FreeEarly{value,..}|ClearWord{value,..} if p.handles.contains(value)),
        );
        for i in &mut b.insts {
            if let Phi { dest, ty, .. } = i
                && p.handles.contains(dest)
            {
                *ty = MirTy::I64;
            }
        }
        let read = results.get(&b.id);
        if let Some(&lhs) = read.or_else(|| options.get(&b.id)) {
            let Some(Terminator::JumpIfMatch {
                taken, not_taken, ..
            }) = b.term
            else {
                return None;
            };
            let rhs = constant(&mut f.types, &mut b.insts, 0);
            let cond = fresh(&mut f.types);
            f.types[cond.index()] = MirTy::Bool;
            let op = if read.is_some() {
                MirCmpOp::Ge
            } else {
                MirCmpOp::Gt
            };
            b.insts.push(Cmp {
                dest: cond,
                op,
                ty: MirTy::I64,
                lhs,
                rhs,
            });
            b.term = Some(Terminator::Br {
                cond,
                taken,
                not_taken,
            });
            f.types[lhs.index()] = MirTy::I64;
        }
    }
    for id in p.handles.iter().chain(&p.errors).chain(&p.values) {
        f.types[id.index()] = MirTy::I64;
    }
    Some(p)
}

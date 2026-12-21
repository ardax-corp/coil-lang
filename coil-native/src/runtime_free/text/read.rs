//! Keep the source read loop and its error branches. A borrowed descriptor
//! never escapes. Each byte vector has exactly one mutable name on every
//! incoming edge. A phi renames that owner, never aliases it.
use super::*;
fn operation(bodies: &[NativeBody], target: Label, name: &str, layout: u8) -> Option<()> {
    let f = &bodies.iter().find(|b| b.entry == Some(target))?.mir;
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let [
        i @ HostInvoke {
            args,
            dest,
            dest_hi: None,
            layout: l,
            ..
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    (f.cleanup.is_none() && host(i, name) && *l == layout && args == &f.params && returns(b, *dest))
        .then_some(())
}

pub(super) fn lower(f: &mut MirFunc, bodies: &[NativeBody], failure: &mut Text) -> Option<()> {
    let [stream] = f.params.as_slice() else {
        return None;
    };
    let stream = *stream;
    if f.cleanup.is_some()
        || f.ret_ty != Some(MirTy::NicheRes)
        || f.ret_hi_ty.is_some()
        || !f.ret_more_tys.is_empty()
    {
        return None;
    }
    let mut views = Views::default();
    let mut fd = BTreeSet::from([stream]);
    let mut reads = BTreeSet::new();
    let mut options = BTreeSet::new();
    let mut errors = BTreeSet::new();
    let mut wait = BTreeSet::new();
    let mut success = BTreeSet::new();
    let mut failed = BTreeSet::new();
    let mut ones = BTreeSet::new();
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
    let mut live = vec![None; f.blocks.len()];
    live[f.entry.index()] = Some(BTreeSet::new());
    let mut todo = vec![f.entry];
    let mut lowered = BTreeMap::new();
    while let Some(id) = todo.pop() {
        let b = &f.blocks[id.index()];
        let mut owned = live[id.index()].clone()?;
        let mut out = vec![];
        let mut term = b.term.clone()?;
        for i in &b.insts {
            *failure = format!(
                "{} read block {} value {}",
                f.name,
                id.index(),
                i.dest().index()
            );
            match i {
                CowPin { dest, src } if fd.contains(src) && uses[dest.index()] == 0 => {}
                Call {
                    dest,
                    target,
                    dest_hi: None,
                    dest_more,
                    args,
                } if dest_more.is_empty()
                    && args.is_empty()
                    && bodies.iter().any(|b| {
                        b.entry == Some(*target) && empty_kind(&b.mir, common::WORD_BYTE)
                    }) =>
                {
                    let slot = views.slot(&mut f.types);
                    out.push(cleanup::copy(*dest, slot));
                    if !owned.insert(*dest) {
                        return None;
                    }
                }
                Phi {
                    dest,
                    ty: MirTy::HeapRef,
                    args,
                } => {
                    if !owned.contains(dest) {
                        if !args.iter().all(|(_, v)| v == dest || fd.contains(v)) {
                            return None;
                        }
                        fd.insert(*dest);
                    }
                    out.push(Phi {
                        dest: *dest,
                        ty: MirTy::I64,
                        args: args.clone(),
                    });
                }
                Cow {
                    dest,
                    src,
                    unique: true,
                    field: None,
                }
                | GcBarrier {
                    dest,
                    object: src,
                    kind: MirGcKind::Safepoint,
                } if owned.remove(src) => {
                    owned.insert(*dest);
                    out.push(cleanup::copy(*dest, *src));
                }
                ClearWord { dest, .. } if uses[dest.index()] == 0 => {}
                ArrayPush {
                    dest,
                    array,
                    value,
                    owned: None,
                } if owned.remove(array) && f.types[value.index()] == MirTy::I64 => {
                    let packed = constant(&mut f.types, &mut out, 1);
                    out.push(direct(
                        *dest,
                        "coil_bootstrap_rf_append",
                        &[*array, *array, *value, packed],
                    ));
                    owned.insert(*dest);
                }
                Index {
                    dest, array, index, ..
                } if owned.contains(array) => {
                    let data = fresh(&mut f.types);
                    let n = fresh(&mut f.types);
                    out.push(direct(data, "rf_items", &[*array]));
                    out.push(direct(n, "rf_view_length", &[*array]));
                    out.push(direct(*dest, "rf_byte", &[data, n, *index]));
                }
                Call {
                    dest,
                    target,
                    dest_hi: None,
                    dest_more,
                    args,
                } if dest_more.is_empty() && fd.contains(args.first()?) => match args.as_slice() {
                    [s, buf] if owned.contains(buf) => {
                        operation(bodies, *target, "read", 40)?;
                        let data = fresh(&mut f.types);
                        let n = fresh(&mut f.types);
                        out.push(direct(data, "rf_items", &[*buf]));
                        out.push(direct(n, "rf_view_length", &[*buf]));
                        out.push(direct(*dest, "rf_file_read", &[*s, data, n]));
                        reads.insert(*dest);
                    }
                    [s] => {
                        operation(bodies, *target, "await_readable", 1)?;
                        out.push(direct(*dest, "rf_wait_read", &[*s]));
                        wait.insert(*dest);
                    }
                    _ => return None,
                },
                MatchPayload {
                    dest,
                    scrutinee,
                    index: 0,
                } => {
                    if reads.contains(scrutinee) {
                        if matches!(&term,Terminator::JumpIfMatch{scrutinee:s,payloads,..} if s==scrutinee && payloads.as_slice()==[*dest])
                        {
                            options.insert(*dest);
                        } else {
                            errors.insert(*dest);
                        }
                    } else if !options.contains(scrutinee) {
                        return None;
                    }
                    out.push(cleanup::copy(*dest, *scrutinee));
                }
                Unary {
                    op: MirUnaryOp::Not,
                    src,
                    ..
                } if wait.contains(src) => out.push(i.clone()),
                Cast {
                    dest,
                    src,
                    kind: MirCastKind::Word,
                    to: MirTy::HeapRef,
                } if wait.contains(src) => {
                    errors.insert(*dest);
                    out.push(cleanup::copy(*dest, *src));
                }
                Cast {
                    dest,
                    src,
                    kind: MirCastKind::Word,
                    to: MirTy::NicheRes,
                } if owned.contains(src) => {
                    success.insert(*dest);
                    out.push(cleanup::copy(*dest, *src));
                }
                Bin {
                    dest,
                    op: MirBinOp::BitOr,
                    lhs,
                    rhs,
                    ..
                } if errors.contains(lhs) && ones.contains(rhs) => {
                    failed.insert(*dest);
                    out.push(Bin {
                        dest: *dest,
                        op: MirBinOp::BitOr,
                        lhs: *lhs,
                        rhs: *rhs,
                        ty: MirTy::I64,
                    });
                }
                Const {
                    dest,
                    c: MirConst::I64(1),
                } => {
                    ones.insert(*dest);
                    out.push(i.clone());
                }
                Const {
                    c: MirConst::I64(_) | MirConst::Bool(_),
                    ..
                }
                | Phi {
                    ty: MirTy::Bool | MirTy::I64,
                    ..
                }
                | Cmp { ty: MirTy::I64, .. }
                | Bin {
                    op: MirBinOp::Add,
                    ty: MirTy::I64,
                    ..
                } => out.push(i.clone()),
                _ => return None,
            }
        }
        match &term {
            Terminator::JumpIfMatch {
                scrutinee,
                tag: 0,
                taken,
                not_taken,
                ..
            } => {
                // read returns a count, EOF (0), WouldBlock (-1), or another error.
                let (op, n) = if reads.contains(scrutinee) {
                    (MirCmpOp::Ge, 0)
                } else if options.contains(scrutinee) {
                    (MirCmpOp::Eq, 0)
                } else if errors.contains(scrutinee) {
                    (MirCmpOp::Eq, -1)
                } else {
                    return None;
                };
                let rhs = constant(&mut f.types, &mut out, n);
                let cond = fresh(&mut f.types);
                f.types[cond.index()] = MirTy::Bool;
                out.push(Cmp {
                    dest: cond,
                    ty: MirTy::I64,
                    op,
                    lhs: *scrutinee,
                    rhs,
                });
                term = Terminator::Br {
                    cond,
                    taken: *taken,
                    not_taken: *not_taken,
                };
            }
            Terminator::Return {
                lo: Some(v),
                hi: None,
                more,
            } if more.is_empty() && (success.contains(v) || failed.contains(v)) => {}
            Terminator::Jump { .. } | Terminator::Br { .. } => {}
            _ => return None,
        }
        for next in term.successors() {
            let mut edge = owned.clone();
            for i in &f.blocks[next.index()].insts {
                if let Phi {
                    dest,
                    ty: MirTy::HeapRef,
                    args,
                } = i
                {
                    let v = args.iter().find(|(p, _)| *p == id)?.1;
                    if !fd.contains(&v) && (!edge.remove(&v) || !edge.insert(*dest)) {
                        return None;
                    }
                }
            }
            match &live[next.index()] {
                None => {
                    live[next.index()] = Some(edge);
                    todo.push(next);
                }
                Some(prior) if prior == &edge => {}
                _ => return None,
            }
        }
        lowered.insert(id, (out, term));
    }
    if reads.is_empty() || success.is_empty() {
        return None;
    }
    for b in &mut f.blocks {
        let (insts, term) = lowered.remove(&b.id)?;
        b.insts = insts;
        b.term = Some(term);
    }
    for ty in &mut f.types {
        if *ty != MirTy::Bool {
            *ty = MirTy::I64;
        }
    }
    f.ret_ty = Some(MirTy::I64);
    views.finish(f, true, &failed)
}

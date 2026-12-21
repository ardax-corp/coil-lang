//! Eliminate a private boxed unit Result followed by immediate propagation.
//! Only the proven error path constructs a record. The regular structured
//! return verifier still owns every field, watch and drop decision.
use super::*;

struct Projection {
    error: BlockId,
    ok: BlockId,
    join: BlockId,
    propagate: BlockId,
    resume: BlockId,
}

fn projection(f: &MirFunc, b: &MirBlock, result: ValueId) -> Option<Projection> {
    let Terminator::JumpIfMatch {
        scrutinee,
        tag: 1,
        payloads,
        taken,
        not_taken,
    } = b.term.as_ref()?
    else {
        return None;
    };
    let [payload] = payloads.as_slice() else {
        return None;
    };
    if *scrutinee != result
        || !matches!(b.insts.last(),Some(MatchPayload{scrutinee:s,index:0,dest}) if s==scrutinee && dest==payload)
    {
        return None;
    }
    let (a, z) = (f.block(*taken), f.block(*not_taken));
    let [
        Cast {
            src,
            dest: e,
            to: MirTy::NicheOpt,
            kind: MirCastKind::Word,
        },
    ] = a.insts.as_slice()
    else {
        return None;
    };
    let [
        Const {
            dest: c,
            c: MirConst::I64(0),
        },
        Cast {
            src: t,
            dest: o,
            to: MirTy::NicheOpt,
            kind: MirCastKind::Word,
        },
    ] = z.insts.as_slice()
    else {
        return None;
    };
    let Some(Terminator::Jump { dest: join }) = a.term else {
        return None;
    };
    if src != payload || t != c || !matches!(z.term,Some(Terminator::Jump{dest}) if dest==join) {
        return None;
    }
    let j = f.block(join);
    let [
        Phi {
            args,
            dest: v,
            ty: MirTy::NicheOpt,
        },
        Unary {
            op: MirUnaryOp::Not,
            src: x,
            dest: test,
        },
    ] = j.insts.as_slice()
    else {
        return None;
    };
    let Some(Terminator::Br {
        cond,
        taken: resume,
        not_taken: propagate,
    }) = j.term
    else {
        return None;
    };
    if x != v
        || *test != cond
        || args.len() != 2
        || !args.contains(&(*taken, *e))
        || !args.contains(&(*not_taken, *o))
    {
        return None;
    }
    let p = f.block(propagate);
    let [
        Cast {
            src: y,
            dest: ptr,
            kind: MirCastKind::Word,
            to: MirTy::HeapRef,
        },
        Cow {
            src,
            dest: raw,
            unique: false,
            field: None,
        },
        GcBarrier {
            object,
            dest: id,
            kind: MirGcKind::Safepoint,
        },
        Const {
            dest: one,
            c: MirConst::I64(1),
        },
        Bin {
            dest,
            op: MirBinOp::BitOr,
            ty: MirTy::NicheRes,
            lhs,
            rhs,
        },
    ] = p.insts.as_slice()
    else {
        return None;
    };
    if y != v
        || ptr != src
        || raw != object
        || lhs != id
        || rhs != one
        || !returns(p, *dest)
        || f.block(resume)
            .insts
            .iter()
            .any(|i| matches!(i, Phi { .. }))
    {
        return None;
    }
    Some(Projection {
        error: *taken,
        ok: *not_taken,
        join,
        propagate,
        resume,
    })
}

fn boxed(i: &[MirInst], tag: u32) -> Option<(ValueId, ValueId)> {
    if tag == 0 {
        return plain_box(i, tag);
    }
    check_box(i, tag, common::pack_word_kinds([common::WORD_POINTER]))
}
pub(super) fn plain_box(i: &[MirInst], tag: u32) -> Option<(ValueId, ValueId)> {
    check_box(i, tag, 0)
}
fn check_box(i: &[MirInst], tag: u32, expected: common::PackedKinds) -> Option<(ValueId, ValueId)> {
    let [
        Alloc {
            dest: raw,
            kind: MirAllocKind::Enum { tag: t },
            elems,
            kinds,
        },
        GcBarrier {
            object,
            dest,
            kind: MirGcKind::Safepoint,
        },
    ] = i
    else {
        return None;
    };
    let [payload] = elems.as_slice() else {
        return None;
    };
    (*t == tag && raw == object && *kinds == expected).then_some((*dest, *payload))
}

// Read through straight-line blocks only, rejecting cycles and effects
// outside the checked constructor and representation stamp.
fn path(f: &MirFunc, mut id: BlockId) -> Option<(Vec<MirInst>, Terminator)> {
    let mut seq = vec![];
    for _ in 0..f.blocks.len() {
        let b = f.block(id);
        seq.extend_from_slice(&b.insts);
        match b.term.as_ref()? {
            Terminator::Jump { dest } => id = *dest,
            end => return Some((seq, end.clone())),
        }
    }
    None
}

fn ret(t: &Terminator) -> Option<ValueId> {
    match t {
        Terminator::Return {
            lo: Some(v),
            hi: None,
            more,
        } if more.is_empty() => Some(*v),
        _ => None,
    }
}

// Specialize the dictionary and the known fieldless variant, then let the
// compiler fold guards. Reject any remaining guard or dynamic payload use.
fn constructor(mut g: MirFunc, tag: u32, dict: i64) -> Option<(Vec<MirInst>, ValueId, ValueId)> {
    if g.cleanup.is_some()
        || g.ret_ty != Some(MirTy::HeapRef)
        || g.ret_hi_ty.is_some()
        || !g.ret_more_tys.is_empty()
    {
        return None;
    }
    let &[input, kind, d] = g.params.as_slice() else {
        return None;
    };
    if g.types[d.index()] != MirTy::I64 {
        return None;
    }
    let key = fresh(&mut g.types);
    g.map_values(|v| if v == d { key } else { v });
    g.blocks[g.entry.index()].insts.insert(
        0,
        Const {
            dest: key,
            c: MirConst::I64(dict),
        },
    );
    for b in &mut g.blocks {
        if let Some(Terminator::JumpIfMatch {
            scrutinee,
            tag: t,
            taken,
            not_taken,
            ref payloads,
        }) = b.term
            && scrutinee == kind
            && payloads.is_empty()
        {
            b.term = Some(Terminator::Jump {
                dest: if t == tag { taken } else { not_taken },
            });
        }
    }
    native_mir::sccp(&mut g);
    g.verify().ok()?;
    g.verify_dominance().ok()?;
    let (entry, t) = path(&g, g.entry)?;
    let [
        MatchPayload {
            dest: unit,
            scrutinee,
            index: 0,
        },
    ] = entry.as_slice()
    else {
        return None;
    };
    let Terminator::JumpIfMatch {
        scrutinee: s,
        tag: 0,
        taken,
        not_taken,
        payloads,
    } = t
    else {
        return None;
    };
    if *scrutinee != input || s != input || payloads != [*unit] {
        return None;
    }
    let (yes, end) = path(&g, taken)?;
    let [
        _,
        _,
        Const {
            dest: stamp,
            c: MirConst::I64(2),
        },
        i @ HostInvoke {
            args,
            native_id: common::VEC_STAMP_ID,
            dest_hi: None,
            ..
        },
    ] = yes.as_slice()
    else {
        return None;
    };
    let (ok, word) = boxed(&yes[..2], 0)?;
    if ok != ret(&end)? || word != *unit || args.as_slice() != [ok, *stamp] || !host(i, "vec_stamp")
    {
        return None;
    }
    let (no, end) = path(&g, not_taken)?;
    let [
        MatchPayload {
            dest: msg,
            scrutinee: s,
            index: 0,
        },
        fields @ ..,
        _,
        _,
    ] = no.as_slice()
    else {
        return None;
    };
    let (err, obj) = boxed(&no[no.len() - 2..], 1)?;
    if err != ret(&end)? || *s != input {
        return None;
    }
    Some((fields.to_vec(), *msg, obj))
}

// Copy only constants and the original record construction, remapping SSA
// definitions. The sole pointer must be the message from the failed input.
fn materialize(
    f: &mut MirFunc,
    input: ValueId,
    template: (Vec<MirInst>, ValueId, ValueId),
) -> Option<MirBlock> {
    let (seq, msg, object) = template;
    let mut b = MirBlock::new(BlockId(0));
    let ty = &mut f.types;
    let string = fresh(ty);
    ty[string.index()] = MirTy::HeapRef;
    b.insts.push(Cast {
        dest: string,
        src: input,
        kind: MirCastKind::Word,
        to: MirTy::HeapRef,
    });
    let mut mapped = BTreeMap::from([(msg, string)]);
    let mut pointers = 0;
    for mut i in seq {
        let t = match &i {
            Const {
                c: MirConst::I64(_),
                ..
            } => MirTy::I64,
            HostInvoke {
                args,
                dest_hi: None,
                ..
            } if host(&i, "string_keep") && args.as_slice() == [msg] => MirTy::HeapRef,
            Alloc {
                kind: MirAllocKind::Object { .. },
                elems,
                ..
            } if elems.is_empty() => MirTy::HeapRef,
            GcBarrier {
                kind: MirGcKind::Safepoint,
                ..
            } => MirTy::HeapRef,
            HeapFieldStore {
                value, owned: None, ..
            } => {
                pointers += usize::from(ty[mapped.get(value)?.index()] == MirTy::HeapRef);
                ty[mapped.get(value)?.index()]
            }
            _ => return None,
        };
        if i.operands().iter().any(|v| !mapped.contains_key(v)) {
            return None;
        }
        i.rewrite_values(|v| mapped[&v]);
        let id = fresh(ty);
        ty[id.index()] = t;
        mapped.insert(i.dest(), id);
        i.rewrite_dests(|_| id);
        b.insts.push(i);
    }
    if pointers != 1 {
        return None;
    }
    let lhs = *mapped.get(&object)?;
    if ty[lhs.index()] != MirTy::HeapRef || lhs == string {
        return None;
    }
    let rhs = constant(ty, &mut b.insts, 1);
    let v = fresh(ty);
    ty[v.index()] = MirTy::NicheRes;
    b.insts.push(Bin {
        dest: v,
        lhs,
        rhs,
        op: MirBinOp::BitOr,
        ty: MirTy::NicheRes,
    });
    b.term = Some(Terminator::Return {
        lo: Some(v),
        hi: None,
        more: vec![],
    });
    Some(b)
}

fn word(f: &MirFunc, v: ValueId) -> Option<i64> {
    match f.def_of(v)?.1 {
        Const {
            c: MirConst::I64(n),
            ..
        } => Some(*n),
        _ => None,
    }
}

// The monomorphized spelling accepts the niche directly and splits
// fieldless or scalar-payload metadata into words. Keep the same
// proof of a single message and a drop-free, nonescaping error.
fn specialized(g: &MirFunc, values: &[i64]) -> Option<(Vec<MirInst>, ValueId, ValueId)> {
    let [r, meta @ ..] = g.params.as_slice() else {
        return None;
    };
    if g.cleanup.is_some()
        || meta.len() != values.len()
        || g.types[r.index()] != MirTy::NicheOpt
        || g.ret_ty != Some(MirTy::HeapRef)
    {
        return None;
    }
    let (
        [
            Unary {
                op: MirUnaryOp::Not,
                src,
                dest,
            },
        ],
        Some(Terminator::Br {
            cond,
            taken,
            not_taken,
        }),
    ) = (g.block(g.entry).insts.as_slice(), &g.block(g.entry).term)
    else {
        return None;
    };
    if src != r || cond != dest {
        return None;
    }
    let (yes, end) = path(g, *taken)?;
    let [
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        Cast {
            src,
            to: MirTy::NicheOpt,
            kind: MirCastKind::Word,
            ..
        },
        Const {
            dest: unit,
            c: MirConst::I64(0),
        },
        _,
        _,
    ] = yes.as_slice()
    else {
        return None;
    };
    if src != z || boxed(&yes[3..], 0)? != (ret(&end)?, *unit) {
        return None;
    }
    let (no, end) = path(g, *not_taken)?;
    let [
        Cast {
            dest: msg,
            src,
            to: MirTy::HeapRef,
            kind: MirCastKind::Word,
        },
        fields @ ..,
        Cast {
            src: obj,
            to: MirTy::NicheOpt,
            kind: MirCastKind::Word,
            ..
        },
        _,
        _,
    ] = no.as_slice()
    else {
        return None;
    };
    if src != r || boxed(&no[no.len() - 2..], 1)? != (ret(&end)?, *obj) {
        return None;
    }
    let mut insts = vec![];
    for (&dest, &n) in meta.iter().zip(values) {
        if g.types[dest.index()] != MirTy::I64 {
            return None;
        }
        insts.push(Const {
            dest,
            c: MirConst::I64(n),
        });
    }
    insts.extend_from_slice(fields);
    Some((insts, *msg, *obj))
}

fn jump(b: &MirBlock) -> Option<BlockId> {
    if let Some(Terminator::Jump { dest }) = b.term {
        Some(dest)
    } else {
        None
    }
}

fn normalize(f: &mut MirFunc, bodies: &[NativeBody], site: BlockId) -> Option<()> {
    let call = f.block(site);
    let [
        before @ ..,
        Call {
            dest: result,
            target,
            args,
            dest_hi: None,
            dest_more,
        },
        MatchPayload { .. },
    ] = call.insts.as_slice()
    else {
        return None;
    };
    if !dest_more.is_empty() {
        return None;
    }
    let p = projection(f, call, *result)?;
    let g = &bodies.iter().find(|b| b.entry == Some(*target))?.mir;
    let [arg, meta @ ..] = args.as_slice() else {
        return None;
    };
    let mut remove = BTreeSet::from([p.join, p.propagate]);
    let (head, n, input, layout) = if f.types[arg.index()] == MirTy::NicheOpt {
        let values = meta
            .iter()
            .map(|v| word(f, *v))
            .collect::<Option<Vec<_>>>()?;
        let pos = before.iter().rposition(|i| i.dest() == *arg)?;
        if !before[pos + 1..].iter().all(|i| matches!(i, Const { .. })) {
            return None;
        }
        (site, pos + 1, *arg, specialized(g, &values)?)
    } else {
        let [kind, d] = meta else { return None };
        let [
            Const {
                dest,
                c: MirConst::I64(dict),
            },
        ] = before
        else {
            return None;
        };
        if dest != d {
            return None;
        }
        let k = f.block(f.def_of(*kind)?.0);
        let [
            Alloc {
                kind: MirAllocKind::Enum { tag },
                dest: a,
                elems,
                kinds: 0,
            },
            GcBarrier {
                dest: v,
                object,
                kind: MirGcKind::Safepoint,
            },
        ] = k.insts.as_slice()
        else {
            return None;
        };
        if v != kind || a != object || !elems.is_empty() || jump(k)? != site {
            return None;
        }
        let phi = f.def_of(*arg)?.0;
        if f.block(phi).insts.len() != 1 {
            return None;
        }
        let mut edge = jump(f.block(phi))?;
        while edge != k.id {
            if !remove.insert(edge) || !f.block(edge).insts.is_empty() {
                return None;
            }
            edge = jump(f.block(edge))?;
        }
        let (source, n, v, ok, bad) = input_box(f, *arg, phi)?;
        remove.extend([ok, bad, phi, k.id, site]);
        (source, n, v, constructor(g.clone(), *tag, *dict)?)
    };
    // Neither an alias of a removed definition nor another entry into
    // the projection is legal. Verify the new CFG before using it.
    let mut region = remove.clone();
    region.extend([p.error, p.ok]);
    if region.contains(&f.entry)
        || region.contains(&head)
        || region.contains(&p.resume)
        || region.iter().any(|id| {
            f.preds_of(*id)
                .iter()
                .any(|q| *q != head && !region.contains(q))
        })
    {
        return None;
    }
    if !matches!(f.block(head).insts.get(n.checked_sub(1)?),Some(Call{dest,..}) if *dest==input) {
        return None;
    }
    let mut error = materialize(f, input, layout)?;
    error.id = p.error;
    f.blocks[p.error.index()] = error;
    let ok = f.block_mut(p.ok);
    ok.insts.clear();
    ok.term = Some(Terminator::Jump { dest: p.resume });
    test_input(f, head, n, input, p.ok, p.error);
    let layout: Vec<_> = f
        .blocks
        .iter()
        .map(|b| b.id)
        .filter(|id| !remove.contains(id))
        .collect();
    f.relayout(&layout);
    f.verify().ok()?;
    f.verify_dominance().ok()
}

pub(super) fn simplify(f: &mut MirFunc, bodies: &[NativeBody]) {
    if f.ret_ty != Some(MirTy::NicheRes)
        || f.ret_hi_ty.is_some()
        || !f
            .blocks
            .iter()
            .any(|b| matches!(b.term, Some(Terminator::JumpIfMatch { tag: 1, .. })))
    {
        return;
    }
    let mut folded = f.clone();
    native_mir::sccp(&mut folded);
    for b in &folded.blocks {
        if matches!(b.term, Some(Terminator::JumpIfMatch { tag: 1, .. })) {
            let mut next = folded.clone();
            if normalize(&mut next, bodies, b.id).is_some() {
                for id in 0..next.blocks.len() {
                    if matches!(
                        next.blocks[id].insts.as_slice(),
                        [Phi { .. }, Const { .. }, Call { .. }]
                    ) {
                        let mut trial = next.clone();
                        if predicate(&mut trial, bodies, BlockId(id as u32)).is_some() {
                            next = trial;
                        }
                    }
                }
                *f = next;
                return;
            }
        }
    }
}

fn input_box(
    f: &MirFunc,
    arg: ValueId,
    site: BlockId,
) -> Option<(BlockId, usize, ValueId, BlockId, BlockId)> {
    let phi = f.block(site);
    let [
        Phi {
            args: edges,
            dest: x,
            ty: MirTy::HeapRef,
        },
        ..,
    ] = phi.insts.as_slice()
    else {
        return None;
    };
    if *x != arg || edges.len() != 2 {
        return None;
    }
    let preds = f.preds_of(edges[0].0);
    let &[source] = preds.as_slice() else {
        return None;
    };
    let h = f.block(source);
    let Some(Terminator::Br {
        cond,
        taken,
        not_taken,
    }) = h.term
    else {
        return None;
    };
    let [
        prefix @ ..,
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        Cmp {
            op: MirCmpOp::Ne,
            ty: MirTy::NicheOpt,
            lhs,
            rhs,
            dest: test,
        },
    ] = h.insts.as_slice()
    else {
        return None;
    };
    if z != rhs || *test != cond || f.types[lhs.index()] != MirTy::NicheOpt {
        return None;
    }
    let (ok, bad) = (f.block(not_taken), f.block(taken));
    let [
        Cast {
            src,
            dest: msg,
            to: MirTy::HeapRef,
            kind: MirCastKind::Word,
        },
        tail @ ..,
    ] = bad.insts.as_slice()
    else {
        return None;
    };
    let (a, unit) = boxed(&ok.insts, 0)?;
    let (b, err) = boxed(tail, 1)?;
    if unit != *z
        || msg != &err
        || src != lhs
        || !edges.contains(&(ok.id, a))
        || !edges.contains(&(bad.id, b))
        || jump(ok)? != phi.id
        || jump(bad)? != phi.id
    {
        return None;
    }
    Some((source, prefix.len(), *lhs, ok.id, bad.id))
}
fn predicate(f: &mut MirFunc, bodies: &[NativeBody], site: BlockId) -> Option<()> {
    let b = f.block(site);
    let [
        Phi { dest: arg, .. },
        Const {
            dest: d,
            c: MirConst::I64(dict),
        },
        Call {
            dest,
            target,
            args,
            dest_hi: None,
            dest_more,
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    if !dest_more.is_empty()
        || args.as_slice() != [*arg, *d]
        || f.types[dest.index()] != MirTy::Bool
    {
        return None;
    }
    let dest = *dest;
    let mut g = bodies
        .iter()
        .find(|w| w.entry == Some(*target))?
        .mir
        .clone();
    if g.cleanup.is_some() || g.ret_ty != Some(MirTy::Bool) {
        return None;
    }
    let &[input, param] = g.params.as_slice() else {
        return None;
    };
    let key = fresh(&mut g.types);
    g.map_values(|v| if v == param { key } else { v });
    g.blocks[g.entry.index()].insts.insert(
        0,
        Const {
            dest: key,
            c: MirConst::I64(*dict),
        },
    );
    native_mir::sccp(&mut g);
    g.verify().ok()?;
    g.verify_dominance().ok()?;
    let (seq, t) = path(&g, g.entry)?;
    let [
        MatchPayload {
            dest: v,
            scrutinee,
            index: 0,
        },
    ] = seq.as_slice()
    else {
        return None;
    };
    let Terminator::JumpIfMatch {
        scrutinee: s,
        tag: 0,
        taken,
        not_taken,
        payloads,
    } = t
    else {
        return None;
    };
    if *scrutinee != input || s != input || payloads != [*v] {
        return None;
    }
    let (source, n, value, ok, bad) = input_box(f, *arg, site)?;
    if f.preds_of(ok) != [source] || f.preds_of(bad) != [source] {
        return None;
    }
    let mut lanes = vec![];
    for (branch, block) in [(taken, ok), (not_taken, bad)] {
        let (insts, end) = path(&g, branch)?;
        let [
            Const {
                dest: x,
                c: MirConst::Bool(bit),
            },
        ] = insts.as_slice()
        else {
            return None;
        };
        if ret(&end)? != *x {
            return None;
        }
        let id = fresh(&mut f.types);
        f.types[id.index()] = MirTy::Bool;
        f.block_mut(block).insts = vec![Const {
            dest: id,
            c: MirConst::Bool(*bit),
        }];
        lanes.push((block, id));
    }
    lanes.sort_by_key(|x| x.0);
    f.block_mut(site).insts = vec![Phi {
        dest,
        ty: MirTy::Bool,
        args: lanes,
    }];
    test_input(f, source, n, value, ok, bad);
    f.verify().ok()?;
    f.verify_dominance().ok()
}
fn test_input(f: &mut MirFunc, head: BlockId, n: usize, input: ValueId, ok: BlockId, bad: BlockId) {
    let cond = fresh(&mut f.types);
    f.types[cond.index()] = MirTy::Bool;
    let h = f.block_mut(head);
    h.insts.truncate(n);
    h.insts.push(Unary {
        dest: cond,
        op: MirUnaryOp::Not,
        src: input,
    });
    h.term = Some(Terminator::Br {
        cond,
        taken: ok,
        not_taken: bad,
    });
}

// Only a known fieldless constructor may lose its allocation. Expose
// the match as a constant branch to the existing MIR dead-edge pass.
// An escaping value or a reachable payload read still requires a box.
pub(super) fn specialize_tag(f: &mut MirFunc, input: ValueId, known: u32) -> Option<()> {
    if f.cleanup.is_some() || f.types[input.index()] != MirTy::HeapRef {
        return None;
    }
    let mut changed = false;
    for b in &mut f.blocks {
        if let Some(Terminator::JumpIfMatch {
            scrutinee,
            tag,
            taken,
            not_taken,
            ref payloads,
        }) = b.term
            && scrutinee == input
        {
            if tag == known && !payloads.is_empty() {
                return None;
            }
            let cond = fresh(&mut f.types);
            f.types[cond.index()] = MirTy::Bool;
            b.insts.push(Const {
                dest: cond,
                c: MirConst::Bool(tag == known),
            });
            b.term = Some(Terminator::Br {
                cond,
                taken,
                not_taken,
            });
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    native_mir::sccp(f);
    f.verify().ok()?;
    f.verify_dominance().ok()
}

// A dynamic fieldless enum may feed only tag tests. No boxed pointer
// exists, so reject every other use before replacing the parameter.
pub(super) fn dynamic_tag(f: &mut MirFunc, input: ValueId) -> Option<()> {
    if f.cleanup.is_some() || f.ty(input) != MirTy::HeapRef {
        return None;
    }
    for b in &mut f.blocks {
        if b.insts.iter().any(|i| i.operands().contains(&input)) {
            return None;
        }
        if let Some(Terminator::JumpIfMatch {
            scrutinee,
            tag,
            taken,
            not_taken,
            ref payloads,
        }) = b.term
            && scrutinee == input
        {
            if !payloads.is_empty() {
                return None;
            }
            let expected = constant(&mut f.types, &mut b.insts, i64::from(tag));
            let cond = fresh(&mut f.types);
            f.types[cond.index()] = MirTy::Bool;
            b.insts.push(Cmp {
                dest: cond,
                op: MirCmpOp::Eq,
                ty: MirTy::I64,
                lhs: input,
                rhs: expected,
            });
            b.term = Some(Terminator::Br {
                cond,
                taken,
                not_taken,
            });
        } else if b.term.as_ref()?.uses().any(|v| v == input) {
            return None;
        }
    }
    f.types[input.index()] = MirTy::I64;
    f.verify().ok()?;
    f.verify_dominance().ok()
}

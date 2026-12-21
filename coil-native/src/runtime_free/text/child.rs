//! Synchronous process ownership. Keep the original flag calculations and
//! branches. The opaque pid can only flow to a unique immediate wait.
//! Reaping removes the sole OS resource. No table id escapes into Coil.
use super::*;

fn get(bodies: &[NativeBody], target: Label) -> Option<&MirFunc> {
    let f = &bodies.iter().find(|b| b.entry == Some(target))?.mir;
    (f.cleanup.is_none() && f.entry.index() == 0).then_some(f)
}

fn release(reg: &Registry, id: u32, bodies: &[NativeBody]) -> Option<()> {
    let f = get(bodies, reg.drop_label(id)?)?;
    let ([p], [b]) = (f.params.as_slice(), f.blocks.as_slice()) else {
        return None;
    };
    let [
        ProductLoad {
            object,
            slot: 0,
            dest,
        },
        i @ HostInvoke { args, .. },
        tail @ ..,
    ] = b.insts.as_slice()
    else {
        return None;
    };
    (*p == *object
        && host(i, "process_release")
        && args.as_slice() == [*dest]
        && tail
            .iter()
            .all(|i| matches!(i, Const { .. } | KeepAlive { .. })))
    .then_some(())
}

// The success edge must wrap exactly the returned OS handle in a
// one-field owner. The failure edge only constructs a discarded error.
pub(super) fn start(f: &mut MirFunc, reg: &Registry, bodies: &[NativeBody]) -> Option<ValueId> {
    let [entry, ok, err, done] = f.blocks.as_slice() else {
        return None;
    };
    let [
        ..,
        i @ HostInvoke {
            dest,
            dest_hi: Some(tag),
            layout: 3,
            args,
            ..
        },
        Const {
            dest: zero,
            c: MirConst::I64(0),
        },
        Cmp {
            dest: test,
            op: MirCmpOp::Eq,
            lhs,
            rhs,
            ..
        },
    ] = entry.insts.as_slice()
    else {
        return None;
    };
    if !host(i, "process_spawn")
        || args.len() != 6
        || tag != lhs
        || zero != rhs
        || entry.id.index() != 0
        || !matches!(entry.term,Some(Terminator::Br{cond,taken,not_taken}) if cond==*test&&taken==ok.id&&not_taken==err.id)
        || !matches!(ok.term,Some(Terminator::Jump{dest}) if dest==done.id)
    {
        return None;
    }
    let [
        Alloc {
            dest: raw,
            kind:
                MirAllocKind::Object {
                    type_id,
                    nfields: 1,
                },
            elems,
            kinds: 1,
        },
        GcBarrier {
            object,
            dest: obj,
            kind: MirGcKind::Safepoint,
        },
        HeapFieldStore {
            object: a,
            index: 0,
            value,
            scalar: true,
            owned: None,
            ..
        },
    ] = ok.insts.as_slice()
    else {
        return None;
    };
    let [
        Cast {
            dest: r,
            src,
            kind: MirCastKind::Word,
            to: MirTy::NicheRes,
        },
    ] = done.insts.as_slice()
    else {
        return None;
    };
    if !elems.is_empty()
        || raw != object
        || obj != a
        || obj != src
        || value != dest
        || !returns(done, *r)
    {
        return None;
    }
    release(reg, *type_id, bodies)?;
    let [
        Cast {
            src: e,
            dest: payload,
            to: MirTy::HeapRef,
            ..
        },
        Alloc {
            kind: MirAllocKind::Enum { .. },
            dest: en,
            elems,
            ..
        },
        GcBarrier {
            object: x, dest: y, ..
        },
        Const {
            dest: one,
            c: MirConst::I64(1),
        },
        Bin {
            op: MirBinOp::BitOr,
            lhs: l,
            rhs: h,
            dest: z,
            ..
        },
    ] = err.insts.as_slice()
    else {
        return None;
    };
    if e != dest
        || elems.as_slice() != [*payload]
        || en != x
        || y != l
        || one != h
        || !returns(err, *z)
    {
        return None;
    }
    let id = *dest;
    f.blocks.truncate(1);
    let b = &mut f.blocks[0];
    b.insts.truncate(b.insts.len() - 2);
    b.term = Some(Terminator::Return {
        lo: Some(id),
        hi: None,
        more: vec![],
    });
    f.ret_ty = Some(MirTy::I64);
    Some(id)
}

fn waits(f: &MirFunc) -> Option<()> {
    let ([p], [b, err, ok]) = (f.params.as_slice(), f.blocks.as_slice()) else {
        return None;
    };
    let [
        ProductLoad {
            object,
            slot: 0,
            dest: handle,
        },
        i @ HostInvoke {
            dest,
            dest_hi: Some(hi),
            layout: 3,
            args,
            ..
        },
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        Cmp {
            op: MirCmpOp::Eq,
            dest: t,
            lhs,
            rhs,
            ..
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    if object != p
        || !host(i, "process_wait")
        || args.as_slice() != [*handle]
        || hi != lhs
        || z != rhs
        || !matches!(b.term,Some(Terminator::Br{cond,taken,not_taken})if cond==*t&&taken==ok.id&&not_taken==err.id)
    {
        return None;
    }
    let [
        Const {
            dest: zero,
            c: MirConst::I64(0),
        },
        KeepAlive { value, .. },
    ] = ok.insts.as_slice()
    else {
        return None;
    };
    if value != p
        || !matches!(ok.term,Some(Terminator::Return{lo:Some(x),hi:Some(y),ref more})if x==*dest&&y==*zero&&more.is_empty())
    {
        return None;
    }
    let [
        Cast { src, .. },
        Alloc {
            kind: MirAllocKind::Enum { .. },
            ..
        },
        GcBarrier { .. },
        Cast { .. },
        Const {
            dest: one,
            c: MirConst::I64(1),
        },
        KeepAlive { .. },
    ] = err.insts.as_slice()
    else {
        return None;
    };
    (*src == *dest && matches!(err.term,Some(Terminator::Return{hi:Some(y),..})if y==*one))
        .then_some(())
}

#[derive(Default)]
pub(super) struct Plan {
    pub starts: BTreeSet<ValueId>,
    pub waits: BTreeMap<ValueId, ValueId>,
    pub failures: BTreeMap<BlockId, (ValueId, ValueId)>,
    pub handles: BTreeSet<ValueId>,
}
pub(super) fn plan(
    f: &MirFunc,
    bodies: &[NativeBody],
    preds: &[usize],
    uses: &[usize],
) -> Option<Plan> {
    let mut plan = Plan::default();
    for b in &f.blocks {
        let [
            Cast {
                dest: child,
                src,
                kind: MirCastKind::Word,
                to: MirTy::HeapRef,
            },
        ] = b.insts.as_slice()
        else {
            continue;
        };
        let Some(Terminator::Jump { dest: next }) = b.term else {
            continue;
        };
        let wait = &f.blocks[next.index()];
        let Some(Call {
            target,
            args,
            dest,
            dest_hi: Some(_),
            dest_more,
        }) = wait.insts.first()
        else {
            continue;
        };
        if args.as_slice() != [*child]
            || !dest_more.is_empty()
            || get(bodies, *target).and_then(waits).is_none()
        {
            continue;
        }
        let parent = f
            .blocks
            .iter()
            .find(|q| matches!(q.term,Some(Terminator::Br{not_taken,..}) if not_taken==b.id))?;
        let Some(Terminator::Br { taken, .. }) = parent.term else {
            return None;
        };
        let [.., Call { dest: id, .. }, _, _, _, _] = parent.insts.as_slice() else {
            return None;
        };
        if id != src
            || channel::success(
                &parent.insts[parent.insts.len() - 4..],
                parent.term.as_ref()?,
                *id,
                preds,
            )? != b.id
            || preds[next.index()] != 1
            || next.index() <= b.id.index()
            || b.id.index() <= parent.id.index()
        {
            return None;
        }
        let keeps = f
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| matches!(i,KeepAlive{value,..} if value==child))
            .count();
        if uses[child.index()] != 1 + keeps {
            return None;
        }
        if uses[src.index()] == 3 {
            let err = &f.blocks[taken.index()];
            let [
                Const {
                    dest: one,
                    c: MirConst::I64(1),
                },
                Bin {
                    op: MirBinOp::Xor,
                    lhs,
                    rhs,
                    dest: r,
                    ..
                },
                Cast {
                    src: x,
                    dest: y,
                    to: MirTy::I64,
                    ..
                },
                Const {
                    dest: t,
                    c: MirConst::I64(1),
                },
            ] = err.insts.as_slice()
            else {
                return None;
            };
            if preds[taken.index()] != 1
                || lhs != src
                || rhs != one
                || r != x
                || !matches!(err.term,Some(Terminator::Return{lo:Some(v),hi:Some(tag),..})if v==*y&&tag==*t)
            {
                return None;
            }
            plan.failures.insert(taken, (*y, *t));
        } else if uses[src.index()] != 2 {
            return None;
        }
        plan.starts.insert(*src);
        plan.waits.insert(*dest, *child);
        plan.handles.insert(*child);
    }
    Some(plan)
}

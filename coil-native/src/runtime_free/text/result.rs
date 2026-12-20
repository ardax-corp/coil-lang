//! Scalar replacement for fallible constructors and optional, drop-free
//! records. The private call returns (scalar or enum tag, owned message or
//! zero, failed). Cranelift supplies the same wide ABI as optional pairs.
//! No object identity, enum representation or message owner can escape.
use super::*;

pub(super) struct Plan {
    pub kind: Kind,
    pub errors: BTreeSet<BlockId>,
    pub forward: BTreeMap<BlockId, ValueId>,
}

pub(super) fn lower(f: &mut MirFunc, registry: &Registry) -> Option<Plan> {
    let kind = match f.ret_ty? {
        MirTy::NicheRes => Kind::FallibleScalar,
        MirTy::NicheOpt => Kind::OptionalRecord,
        _ => return None,
    };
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
    let once = |v: &ValueId| uses[v.index()] == 1;
    let mut plan = Plan {
        kind,
        errors: BTreeSet::new(),
        forward: BTreeMap::new(),
    };
    let mut saw = false;
    let mut blocks = f.blocks.clone();
    let mut types = f.types.clone();
    for b in &mut blocks {
        let Terminator::Return {
            lo: Some(result),
            hi,
            more,
        } = b.term.as_mut()?
        else {
            continue;
        };
        if !once(result) || hi.is_some() || !more.is_empty() {
            return None;
        }
        // Keep the original cleanup operations. Never manufacture or
        // remove a destructor to make a return fit this representation.
        let cleanup = b.insts.split_off(
            b.insts
                .iter()
                .rposition(|i| !matches!(i, KeepAlive { .. }))?
                + 1,
        );
        let original = *result;
        let (first, second, failed) = match b.insts.as_slice() {
            [
                ..,
                Const {
                    dest: z,
                    c: MirConst::I64(0),
                },
                Cast {
                    src,
                    dest,
                    kind: MirCastKind::Word,
                    to: MirTy::NicheOpt,
                },
            ] if kind == Kind::OptionalRecord && dest == result && src == z => {
                let zero = *z;
                b.insts.pop();
                (zero, zero, false)
            }
            [
                ..,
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
                    dest: obj,
                    object,
                    kind: MirGcKind::Safepoint,
                },
                HeapFieldStore {
                    object: a,
                    index: 0,
                    scalar: true,
                    value,
                    owned: None,
                    dest: unused,
                },
                Cast {
                    dest,
                    src,
                    to: MirTy::NicheRes,
                    kind: MirCastKind::Word,
                },
            ] if kind == Kind::FallibleScalar
                && dest == result
                && elems.is_empty()
                && raw == object
                && obj == src
                && obj == a
                && once(raw)
                && uses[obj.index()] == 2
                && uses[unused.index()] == 0
                && types[value.index()] == MirTy::I64
                && !registry.has_drop(*type_id) =>
            {
                let v = *value;
                b.insts.truncate(b.insts.len() - 4);
                saw = true;
                (v, constant(&mut types, &mut b.insts, 0), false)
            }
            [
                Cast {
                    src: lhs,
                    dest: y,
                    kind: MirCastKind::Word,
                    to: MirTy::HeapRef,
                },
                Cow {
                    dest: z,
                    src: t,
                    field: None,
                    ..
                },
                GcBarrier {
                    object,
                    dest: w,
                    kind: MirGcKind::Safepoint,
                },
                Cast {
                    src: u,
                    dest,
                    to: MirTy::NicheOpt,
                    kind: MirCastKind::Word,
                },
            ] if kind == Kind::OptionalRecord
                && dest == result
                && (y, z, w) == (t, object, u)
                && [y, z, w].into_iter().all(once) =>
            {
                plan.forward.insert(b.id, *lhs);
                b.insts.clear();
                saw = true;
                (fresh(&mut types), fresh(&mut types), true)
            }
            [
                Const {
                    dest: one,
                    c: MirConst::I64(1),
                },
                Bin {
                    dest: x,
                    op: MirBinOp::Xor,
                    ty: MirTy::NicheRes,
                    lhs,
                    rhs,
                },
                Cast {
                    src,
                    dest: y,
                    kind: MirCastKind::Word,
                    to: MirTy::HeapRef,
                },
                Cow {
                    dest: z,
                    src: t,
                    field: None,
                    ..
                },
                GcBarrier {
                    object,
                    dest: w,
                    kind: MirGcKind::Safepoint,
                },
                Cast {
                    src: u,
                    dest,
                    to: MirTy::NicheOpt,
                    kind: MirCastKind::Word,
                },
            ] if kind == Kind::OptionalRecord
                && dest == result
                && (one, x, y, z, w) == (rhs, src, t, object, u)
                && [one, x, y, z, w].into_iter().all(once) =>
            {
                // The caller must prove an exclusive error edge from a
                // compatible wide call before this transfer can be emitted.
                plan.forward.insert(b.id, *lhs);
                b.insts.clear();
                saw = true;
                (fresh(&mut types), fresh(&mut types), true)
            }
            seq => {
                let (prefix, owner) = match seq {
                    [
                        prefix @ ..,
                        Cast {
                            dest,
                            src,
                            to: MirTy::NicheOpt,
                            kind: MirCastKind::Word,
                        },
                    ] if dest == result && kind == Kind::OptionalRecord => (prefix, src),
                    [
                        prefix @ ..,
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
                    ] if dest == result
                        && kind == Kind::FallibleScalar
                        && one == rhs
                        && once(one) =>
                    {
                        (prefix, lhs)
                    }
                    _ => return None,
                };
                let [
                    before @ ..,
                    Alloc {
                        dest: raw,
                        kind:
                            MirAllocKind::Object {
                                type_id,
                                nfields: 2,
                            },
                        elems,
                        kinds,
                    },
                    GcBarrier {
                        dest: obj,
                        object,
                        kind: MirGcKind::Safepoint,
                    },
                    HeapFieldStore {
                        index: 0,
                        scalar: false,
                        value: tag,
                        owned: None,
                        object: a,
                        dest: unused,
                    },
                ] = prefix.get(..prefix.iter().rposition(|i| matches!(i, Alloc { .. }))? + 3)?
                else {
                    return None;
                };
                if *kinds != common::pack_word_kinds([common::WORD_POINTER; 2])
                    || !elems.is_empty()
                    || raw != object
                    || !once(raw)
                    || obj != a
                    || obj != owner
                    || uses[obj.index()] != 3
                    || uses[unused.index()] != 0
                    || registry.has_drop(*type_id)
                {
                    return None;
                }
                let [
                    keepers @ ..,
                    HeapFieldStore {
                        index: 1,
                        scalar: false,
                        value: message,
                        owned: None,
                        object: c,
                        dest: unused,
                    },
                ] = &prefix[before.len() + 3..]
                else {
                    return None;
                };
                if c != owner || uses[unused.index()] != 0 {
                    return None;
                }
                let msg = match keepers {
                    [] => *message,
                    [i @ HostInvoke { dest, args, .. }]
                        if dest == message
                            && once(dest)
                            && host(i, "string_keep")
                            && args.len() == 1 =>
                    {
                        args[0]
                    }
                    _ => return None,
                };
                let pos = before
                    .iter()
                    .position(|i| i.dest() == *tag)?
                    .checked_sub(1)?;
                let [
                    Alloc {
                        dest: r,
                        kind: MirAllocKind::Enum { tag: n },
                        elems,
                        kinds: 0,
                    },
                    GcBarrier {
                        object: o,
                        kind: MirGcKind::Safepoint,
                        ..
                    },
                ] = &before[pos..pos + 2]
                else {
                    return None;
                };
                if r != o || !once(r) || !once(tag) || !elems.is_empty() {
                    return None;
                }
                let (v, n, len) = (*tag, *n, before.len());
                types[v.index()] = MirTy::I64;
                b.insts.truncate(len);
                b.insts.splice(
                    pos..pos + 2,
                    [Const {
                        dest: v,
                        c: MirConst::I64(n.into()),
                    }],
                );
                saw = true;
                plan.errors.insert(b.id);
                (v, msg, true)
            }
        };
        b.insts.extend(cleanup);
        types[original.index()] = MirTy::Bool;
        b.insts.push(Const {
            dest: original,
            c: MirConst::Bool(failed),
        });
        *result = first;
        *hi = Some(second);
        more.push(original);
    }
    if !saw {
        return None;
    }
    f.blocks = blocks;
    f.types = types;
    f.set_wide_result(&[MirTy::I64, MirTy::I64, MirTy::Bool]);
    Some(plan)
}

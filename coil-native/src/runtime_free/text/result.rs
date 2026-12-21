//! Scalar replacement for fallible constructors and optional, drop-free
//! records. The private call returns (scalar or enum tag, owned text or
//! zero, failed). Cranelift supplies the same wide ABI as optional pairs.
//! No object identity, enum representation or message owner can escape.
use super::*;

pub(super) struct Plan {
    pub kind: Kind,
    pub text_owners: BTreeSet<BlockId>,
    pub forward: BTreeMap<BlockId, ValueId>,
}

pub(super) fn lower(f: &mut MirFunc, registry: &Registry) -> Option<Plan> {
    let kind = match f.ret_ty? {
        MirTy::NicheRes => Kind::FallibleScalar,
        MirTy::I64 if f.ret_hi_ty == Some(MirTy::I64) => Kind::FallibleWord,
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
        text_owners: BTreeSet::new(),
        forward: BTreeMap::new(),
    };
    let mut saw = false;
    let mut success_shape = None;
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
        if !more.is_empty() {
            return None;
        }
        // Already-wide MIR returns encode the tag in a separate word.
        // Keep the success value intact, and require a proven record on
        // every error path before committing the cloned body.
        if kind == Kind::FallibleWord {
            let tag = hi.take()?;
            let Some(Const {
                dest,
                c: MirConst::I64(bit @ (0 | 1)),
            }) = b.insts.last()
            else {
                return None;
            };
            if *dest != tag || !once(&tag) {
                return None;
            }
            let bit = *bit;
            b.insts.pop();
            if bit == 0 {
                if types[result.index()] != MirTy::I64 {
                    return None;
                }
                *hi = Some(constant(&mut types, &mut b.insts, 0));
                types[tag.index()] = MirTy::Bool;
                b.insts.push(Const {
                    dest: tag,
                    c: MirConst::Bool(false),
                });
                more.push(tag);
                continue;
            }
        }
        if !once(result) || hi.is_some() {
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
                    kinds,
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
                && *kinds == common::pack_word_kinds([common::WORD_SCALAR])
                && matches!(types[value.index()], MirTy::I64 | MirTy::Bool)
                && !registry.has_drop(*type_id) =>
            {
                let mut v = *value;
                let ty = types[v.index()];
                if success_shape.replace(ty).is_some_and(|old| old != ty) {
                    return None;
                }
                b.insts.truncate(b.insts.len() - 4);
                if ty == MirTy::Bool {
                    let dest = fresh(&mut types);
                    b.insts.push(Cast {
                        dest,
                        src: v,
                        kind: MirCastKind::Word,
                        to: MirTy::I64,
                    });
                    v = dest;
                }
                saw = true;
                (v, constant(&mut types, &mut b.insts, 0), false)
            }
            // A single managed text field may escape in the same owner
            // lane used by errors. Require the compiler's string_keep and
            // exact use counts. The outer object has no observable identity.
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
                    kinds,
                },
                GcBarrier {
                    dest: obj,
                    object,
                    kind: MirGcKind::Safepoint,
                },
                i @ HostInvoke {
                    dest: kept,
                    dest_hi: None,
                    layout: 0,
                    args,
                    ..
                },
                HeapFieldStore {
                    object: a,
                    index: 0,
                    scalar: false,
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
                && *kinds == common::pack_word_kinds([common::WORD_POINTER])
                && (raw, obj, obj, kept) == (object, src, a, value)
                && once(raw)
                && uses[obj.index()] == 2
                && once(kept)
                && uses[unused.index()] == 0
                && !registry.has_drop(*type_id)
                && host(i, "string_keep")
                && args.len() == 1
                && types[args[0].index()] == MirTy::HeapRef =>
            {
                if success_shape
                    .replace(MirTy::HeapRef)
                    .is_some_and(|old| old != MirTy::HeapRef)
                {
                    return None;
                }
                let text = args[0];
                b.insts.truncate(b.insts.len() - 5);
                plan.kind = Kind::FallibleTextRecord;
                plan.text_owners.insert(b.id);
                saw = true;
                (constant(&mut types, &mut b.insts, 0), text, false)
            }
            // A ? edge into a record result re-tags the same error.
            // Strip only the single-use forwarding chain. Emission still
            // requires its exclusive predecessor and a watched error lane.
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
                Const {
                    dest: one,
                    c: MirConst::I64(1),
                },
                Bin {
                    dest,
                    op: MirBinOp::BitOr,
                    ty: MirTy::NicheRes,
                    lhs: u,
                    rhs,
                },
            ] if kind == Kind::FallibleScalar
                && dest == result
                && (y, z, w, one) == (t, object, u, rhs)
                && [y, z, w, one].into_iter().all(once) =>
            {
                plan.forward.insert(b.id, *lhs);
                b.insts.clear();
                (fresh(&mut types), fresh(&mut types), true)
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
            // A unit result with a direct text error needs the same owner
            // lane but has no enum object. Require an actual string producer.
            [
                ..,
                HostInvoke {
                    native_id: common::STRING_CONCAT_ID,
                    dest: message,
                    ..
                },
                Cast {
                    dest,
                    src,
                    kind: MirCastKind::Word,
                    to: MirTy::NicheOpt,
                },
            ] if kind == Kind::OptionalRecord
                && dest == result
                && src == message
                && once(message)
                && (!saw || plan.kind == Kind::OptionalText) =>
            {
                let message = *message;
                b.insts.pop();
                saw = true;
                plan.kind = Kind::OptionalText;
                plan.text_owners.insert(b.id);
                (constant(&mut types, &mut b.insts, 0), message, true)
            }
            seq => {
                if plan.kind == Kind::OptionalText {
                    return None;
                }
                let (prefix, owner) = match seq {
                    [
                        prefix @ ..,
                        Cast {
                            dest,
                            src,
                            to: MirTy::I64,
                            kind: MirCastKind::Word,
                        },
                    ] if dest == result && kind == Kind::FallibleWord => (prefix, src),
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
                plan.text_owners.insert(b.id);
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
    if plan.kind == Kind::OptionalText && !plan.forward.is_empty() {
        return None;
    }
    if !saw {
        return None;
    }
    f.blocks = blocks;
    f.types = types;
    f.set_wide_result(&[MirTy::I64, MirTy::I64, MirTy::Bool]);
    Some(plan)
}

// A discarded error converted to None and immediately tested takes the
// same branch as the original Result. Prove the projection is pure and
// restore the ordinary match so its ownership and cleanup stay shared.
fn projects_success(f: &MirFunc) -> Option<()> {
    let [v] = f.params.as_slice() else {
        return None;
    };
    let [test, yes, no] = f.blocks.as_slice() else {
        return None;
    };
    if f.entry != test.id
        || f.cleanup.is_some()
        || f.ret_ty != Some(MirTy::NicheOpt)
        || f.ty(*v) != MirTy::NicheRes
        || channel::success(&test.insts, test.term.as_ref()?, *v, &[0, 1, 1])? != yes.id
        || !matches!(test.term,Some(Terminator::Br{taken,..}) if taken==no.id)
    {
        return None;
    }
    let [
        Cast {
            src,
            dest: a,
            kind: MirCastKind::Word,
            to: MirTy::HeapRef,
        },
        Cow {
            dest: b,
            src: t,
            field: None,
            ..
        },
        GcBarrier {
            object,
            dest: c,
            kind: MirGcKind::Safepoint,
        },
        Cast {
            src: u,
            dest: d,
            kind: MirCastKind::Word,
            to: MirTy::NicheOpt,
        },
    ] = yes.insts.as_slice()
    else {
        return None;
    };
    let [
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        Cast {
            src: q,
            dest: nil,
            kind: MirCastKind::Word,
            to: MirTy::NicheOpt,
        },
    ] = no.insts.as_slice()
    else {
        return None;
    };
    ((v, a, b, c, z) == (src, t, object, u, q) && returns(yes, *d) && returns(no, *nil))
        .then_some(())
}

pub(super) fn simplify_process_options(f: &mut MirFunc, bodies: &[NativeBody]) {
    let mut remap = BTreeMap::new();
    for b in &mut f.blocks {
        let [
            ..,
            op @ HostInvoke { dest: result, .. },
            Call {
                dest: value,
                target,
                args,
                dest_hi: None,
                dest_more,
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
        if !(host(op, "env_var") || host(op, "env_cwd"))
            || !dest_more.is_empty()
            || args.as_slice() != [*result]
            || src != value
            || !matches!(b.term,Some(Terminator::Br{cond,..}) if cond==*test)
            || bodies
                .iter()
                .find(|fnc| fnc.entry == Some(*target))
                .and_then(|fnc| projects_success(&fnc.mir))
                .is_none()
        {
            continue;
        }
        let (result, test) = (*result, *test);
        remap.insert(*value, result);
        b.insts.truncate(b.insts.len() - 2);
        let one = constant(&mut f.types, &mut b.insts, 1);
        let bit = fresh(&mut f.types);
        b.insts.push(Bin {
            dest: bit,
            op: MirBinOp::BitAnd,
            ty: MirTy::I64,
            lhs: result,
            rhs: one,
        });
        let zero = constant(&mut f.types, &mut b.insts, 0);
        b.insts.push(Cmp {
            dest: test,
            op: MirCmpOp::Ne,
            ty: MirTy::I64,
            lhs: bit,
            rhs: zero,
        });
    }
    if !remap.is_empty() {
        f.map_values(|v| remap.get(&v).copied().unwrap_or(v));
    }
}

// Define the scalar payload only on the unique success edge. MIR dominance
// verification consequently rejects any use as an error payload.
#[allow(clippy::too_many_arguments)]
pub(super) fn scalar_success(
    dest: ValueId,
    hi: ValueId,
    rest: &[MirInst],
    term: &Terminator,
    preds: &[usize],
    uses: &[usize],
    bid: usize,
    types: &mut Vec<MirTy>,
    returns: &mut BTreeMap<ValueId, ValueId>,
    success: &mut BTreeMap<BlockId, (ValueId, ValueId)>,
) -> Option<ValueId> {
    if uses[hi.index()] != 1 {
        return None;
    }
    if rest.iter().all(|i| matches!(i, KeepAlive { .. }))
        && matches!(term,Terminator::Return{lo:Some(v),hi:Some(h),more}if *v==dest&&*h==hi&&more.is_empty())
        && uses[dest.index()] == 1
    {
        returns.insert(dest, hi);
        return Some(dest);
    }
    let [
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        Cmp {
            dest: test,
            op: MirCmpOp::Eq,
            lhs,
            rhs,
            ..
        },
    ] = rest
    else {
        return None;
    };
    let Terminator::Br { cond, taken, .. } = term else {
        return None;
    };
    if *lhs != hi
        || rhs != z
        || cond != test
        || uses[test.index()] != 1
        || preds[taken.index()] != 1
        || taken.index() <= bid
    {
        return None;
    }
    // The raw tagged word may be MaybeObj. Only the success edge
    // receives a scalar, after the original tag comparison.
    types[dest.index()] = MirTy::I64;
    let raw = fresh(types);
    success.insert(*taken, (dest, raw));
    Some(raw)
}

// Prove a Result -> Option projection, including its discarded error arm.
// The byte decoder produces a new, unaliased allocation on success and
// already released the invalid input copy before returning the error tag.
pub(super) fn projects_ok(bodies: &[NativeBody], target: Label) -> Option<()> {
    let f = &bodies.iter().find(|b| b.entry == Some(target))?.mir;
    let ([arg], [entry, yes, no]) = (f.params.as_slice(), f.blocks.as_slice()) else {
        return None;
    };
    let term = entry.term.as_ref()?;
    if f.cleanup.is_some()
        || f.entry != entry.id
        || !matches!(term,Terminator::Br{taken,..} if *taken==no.id)
        || channel::success(&entry.insts, term, *arg, &[0, 1, 1])? != yes.id
    {
        return None;
    }
    let [
        Cast {
            src,
            dest: a,
            kind: MirCastKind::Word,
            to: MirTy::HeapRef,
        },
        Cow {
            src: b,
            dest: c,
            field: None,
            ..
        },
        GcBarrier {
            object: d, dest: e, ..
        },
        Cast {
            src: x,
            dest: some,
            kind: MirCastKind::Word,
            to: MirTy::NicheOpt,
        },
    ] = yes.insts.as_slice()
    else {
        return None;
    };
    let [
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        Cast {
            src: y,
            dest: none,
            kind: MirCastKind::Word,
            to: MirTy::NicheOpt,
        },
    ] = no.insts.as_slice()
    else {
        return None;
    };
    (src == arg
        && a == b
        && c == d
        && e == x
        && y == z
        && returns(yes, *some)
        && returns(no, *none))
    .then_some(())
}

// Verify the complete conversion from a tagged boolean Result to Option.
// In particular the error edge may only discard the unobserved payload.
pub(super) fn projects_bool(bodies: &[NativeBody], target: Label) -> Option<()> {
    let f = &bodies.iter().find(|b| b.entry == Some(target))?.mir;
    let ([value, tag], [entry, yes, no]) = (f.params.as_slice(), f.blocks.as_slice()) else {
        return None;
    };
    let [
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        Cmp {
            dest: test,
            op: MirCmpOp::Eq,
            ty: MirTy::I64,
            lhs,
            rhs,
        },
    ] = entry.insts.as_slice()
    else {
        return None;
    };
    let [
        Cast {
            src,
            dest: v,
            kind: MirCastKind::Word,
            to: MirTy::Bool,
        },
        Const {
            dest: one,
            c: MirConst::I64(1),
        },
    ] = yes.insts.as_slice()
    else {
        return None;
    };
    let [
        Const {
            dest: absent,
            c: MirConst::Bool(false),
        },
        Const {
            dest: zero,
            c: MirConst::I64(0),
        },
    ] = no.insts.as_slice()
    else {
        return None;
    };
    let pair = |b: &MirBlock, x, y| matches!(&b.term,Some(Terminator::Return{lo:Some(a),hi:Some(b),more}) if (*a,*b)==(x,y)&&more.is_empty());
    (f.cleanup.is_none() && f.entry==entry.id && (lhs,rhs,src)==(tag,z,value)
     && matches!(entry.term,Some(Terminator::Br{cond,taken,not_taken}) if cond==*test && taken==yes.id && not_taken==no.id)
     && pair(yes,*v,*one)&&pair(no,*absent,*zero)).then_some(())
}

// Recognize the entire pure two-word Result.ok implementation. In
// particular, None must not inspect the payload or run user cleanup.
fn scalar_ok(f: &MirFunc) -> bool {
    let ([value, tag], [entry, yes, no]) = (f.params.as_slice(), f.blocks.as_slice()) else {
        return false;
    };
    let [
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        Cmp {
            dest: test,
            op: MirCmpOp::Eq,
            ty: MirTy::I64,
            lhs,
            rhs,
        },
    ] = entry.insts.as_slice()
    else {
        return false;
    };
    let [
        Const {
            dest: one,
            c: MirConst::I64(1),
        },
    ] = yes.insts.as_slice()
    else {
        return false;
    };
    let [
        Const {
            dest: nil,
            c: MirConst::I64(0),
        },
        Const {
            dest: none,
            c: MirConst::I64(0),
        },
    ] = no.insts.as_slice()
    else {
        return false;
    };
    f.cleanup.is_none()
        && f.entry == entry.id
        && lhs == tag
        && rhs == z
        && matches!(&entry.term,Some(Terminator::Br{cond,taken,not_taken}) if cond==test && *taken==yes.id && *not_taken==no.id)
        && matches!(&yes.term,Some(Terminator::Return{lo:Some(v),hi:Some(h),more}) if v==value && h==one && more.is_empty())
        && matches!(&no.term,Some(Terminator::Return{lo:Some(v),hi:Some(h),more}) if v==nil && h==none && more.is_empty())
}

// Normalize a projection immediately tested for Some to a direct Ok
// test. Only a proved tagged call can consume the rewrite. The original
// error word is never substituted for the zero in None on any live path.
pub(super) fn fold_projections(
    f: &mut MirFunc,
    bodies: &[NativeBody],
    uses: &[usize],
    preds: &[usize],
) -> BTreeSet<ValueId> {
    let mut pending = BTreeSet::new();
    for bid in 0..f.blocks.len() {
        let b = &f.blocks[bid];
        let [
            ..,
            Call {
                dest: v,
                dest_hi: Some(h),
                dest_more,
                ..
            },
            Call {
                dest: x,
                dest_hi: Some(t),
                target,
                args,
                dest_more: extra,
            },
            Const {
                dest: one,
                c: MirConst::I64(1),
            },
            Cmp {
                dest: test,
                op: MirCmpOp::Eq,
                ty: MirTy::I64,
                lhs,
                rhs,
            },
        ] = b.insts.as_slice()
        else {
            continue;
        };
        let Some(Terminator::Br { cond, taken, .. }) = &b.term else {
            continue;
        };
        if args.as_slice() != [*v, *h]
            || !dest_more.is_empty()
            || !extra.is_empty()
            || lhs != t
            || rhs != one
            || cond != test
            || preds[taken.index()] != 1
            || [v, h, t, one, test].iter().any(|a| uses[a.index()] != 1)
            || f.types[x.index()] != MirTy::I64
            || !bodies
                .iter()
                .any(|w| w.entry == Some(*target) && scalar_ok(&w.mir))
        {
            continue;
        }
        let dom = Dominators::new(f, &f.preds());
        if !f.blocks.iter().all(|block| {
            let safe = dom.dominates(*taken, block.id);
            block.insts.iter().all(|i| match i {
                Phi { args, .. } => args
                    .iter()
                    .all(|(p, w)| w != x || dom.dominates(*taken, *p)),
                _ => safe || !i.operands().contains(x),
            }) && (safe
                || !block
                    .term
                    .as_ref()
                    .is_some_and(|term| term.uses().any(|v| v == *x)))
        }) {
            continue;
        }
        let (lo, hi) = (*x, *t);
        let ins = &mut f.blocks[bid].insts;
        let n = ins.len();
        let Call { dest, dest_hi, .. } = &mut ins[n - 4] else {
            unreachable!()
        };
        *dest = lo;
        *dest_hi = Some(hi);
        ins.remove(n - 3);
        let Const { c, .. } = &mut ins[n - 3] else {
            unreachable!()
        };
        *c = MirConst::I64(0);
        pending.insert(lo);
    }
    pending
}

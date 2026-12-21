//! A local list of C allocations is represented by an exclusive word view.
//! No user method is replaced unless its entire release loop is proved.
//! The allocation method keeps the source arithmetic, checks and FFI call.
use super::*;
fn get(bodies: &[NativeBody], label: Label) -> Option<&MirFunc> {
    let f = &bodies.iter().find(|b| b.entry == Some(label))?.mir;
    (f.entry.index() == 0 && f.cleanup.is_none()).then_some(f)
}
fn jumps(b: &MirBlock, next: &MirBlock) -> bool {
    matches!(b.term,Some(Terminator::Jump{dest}) if dest==next.id)
}
pub(super) fn factory(pool: &Pool<'_>, bodies: &[NativeBody], target: Label) -> Option<Label> {
    let f = get(bodies, target)?;
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let [
        Alloc {
            dest: a,
            kind: MirAllocKind::Array,
            elems,
            kinds: 1,
        },
        GcBarrier {
            dest: v,
            object: o,
            kind: MirGcKind::Safepoint,
        },
        Alloc {
            dest: r,
            kind:
                MirAllocKind::Object {
                    type_id,
                    nfields: 1,
                },
            elems: args,
            kinds: 2,
        },
        GcBarrier {
            dest: obj,
            object: q,
            kind: MirGcKind::Safepoint,
        },
        HeapFieldStore {
            object,
            index: 0,
            value,
            owned: None,
            scalar: false,
            ..
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    if !f.params.is_empty()
        || !elems.is_empty()
        || !args.is_empty()
        || a != o
        || v != value
        || r != q
        || object != obj
        || !returns(b, *obj)
    {
        return None;
    }
    let drop = get(bodies, pool.startup.registry.drop_label(*type_id)?)?;
    let ([p], [b]) = (drop.params.as_slice(), drop.blocks.as_slice()) else {
        return None;
    };
    let [
        Call {
            target: reset,
            args,
            dest_hi: None,
            dest_more,
            ..
        },
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        KeepAlive { value, .. },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    if args.as_slice() != [*p] || !dest_more.is_empty() || value != p || !returns(b, *z) {
        return None;
    }
    let mut clear = get(bodies, *reset)?.clone();
    native_mir::destprop(&mut clear);
    let ([p], [start, test, release, end]) = (clear.params.as_slice(), clear.blocks.as_slice())
    else {
        return None;
    };
    let [
        ProductLoad {
            dest: words,
            object,
            slot: 0,
        },
        ArrayLen { array, dest: n },
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
    ] = start.insts.as_slice()
    else {
        return None;
    };
    let [
        Phi {
            dest: i,
            ty: MirTy::I64,
            args: edges,
        },
        Cmp {
            dest: flag,
            lhs,
            rhs,
            ty: MirTy::I64,
            op: MirCmpOp::Lt,
        },
    ] = test.insts.as_slice()
    else {
        return None;
    };
    let [
        Index {
            dest: ptr,
            array: source,
            index,
            ..
        },
        LoadStatic { dest: a, slot: x },
        LoadStatic { dest: b, slot: y },
        LoadStatic { dest: c, slot: w },
        ExternCall { sig, args, .. },
        Const {
            dest: one,
            c: MirConst::I64(1),
        },
        Bin {
            dest: next,
            op: MirBinOp::Add,
            ty: MirTy::I64,
            lhs: l,
            rhs: r,
        },
    ] = release.insts.as_slice()
    else {
        return None;
    };
    let [
        Call {
            dest: empty,
            target,
            args: inputs,
            dest_hi: None,
            dest_more,
        },
        HeapFieldStore {
            object: owner,
            index: 0,
            value,
            owned: None,
            scalar: false,
            ..
        },
        Const {
            dest: zero,
            c: MirConst::I64(0),
        },
        KeepAlive { value: kept, .. },
    ] = end.insts.as_slice()
    else {
        return None;
    };
    if object != p
        || words != array
        || !jumps(start, test)
        || lhs != i
        || rhs != n
        || !matches!(test.term,Some(Terminator::Br{cond,taken,not_taken}) if cond==*flag && taken==release.id && not_taken==end.id)
        || edges.as_slice() != [(start.id, *z), (release.id, *next)]
        || source != words
        || index != i
        || l != i
        || r != one
        || !jumps(release, test)
        || sig.symbol != "free"
        || sig.params != [common::tag::INT]
        || sig.ret != common::tag::VOID
        || sig.variadic.is_some()
        || !sig.structs.is_empty()
        || args.as_slice() != [*a, *b, *c, *ptr]
        || !pool
            .imports
            .iter()
            .zip(pool.slots)
            .any(|(name, slots)| *name == "free" && *slots == [*x, *y, *w])
        || !inputs.is_empty()
        || !dest_more.is_empty()
        || empty_view(*target, bodies) != Some(Kind::Words)
        || owner != p
        || empty != value
        || kept != p
        || !returns(end, *zero)
    {
        return None;
    }
    Some(*reset)
}

// Require a single acquisition and one terminal append. All edges between
// them are non-reentrant and acyclic. Uncommitted blocks stay guarded
// during alignment checks, explicit panic and fallible vector growth.
pub(super) fn allocation(f: &MirFunc, owner: ValueId) -> Option<ValueId> {
    let mut pointer = None;
    let mut terminal = None;
    for b in &f.blocks {
        if let [
            Cow {
                src,
                dest: raw,
                unique: true,
                field: Some(0),
            },
            GcBarrier {
                object,
                dest: place,
                ..
            },
            ProductLoad {
                object: base,
                slot: 0,
                dest: arr,
            },
            ArrayPush {
                array,
                dest: pushed,
                value,
                owned: None,
            },
            GcBarrier { object: obj, .. },
            KeepAlive { value: kept, .. },
        ] = b.insts.as_slice()
        {
            if *src != owner
                || object != raw
                || base != src
                || array != arr
                || pushed != obj
                || kept != src
                || !returns(b, *value)
                || terminal.replace(*value).is_some()
                || f.blocks
                    .iter()
                    .flat_map(|b| &b.insts)
                    .any(|i| i.operands().contains(place))
            {
                return None;
            }
            continue;
        }
        for i in &b.insts {
            match i {
                ExternCall { sig, dest, args }
                    if sig.symbol == "calloc"
                        && sig.params == [common::tag::INT; 2]
                        && sig.ret == common::tag::INT
                        && !args.contains(&owner) =>
                {
                    if pointer.replace(*dest).is_some() {
                        return None;
                    }
                    let [
                        ..,
                        ExternCall { dest: raw, .. },
                        Const {
                            dest: z,
                            c: MirConst::I64(0),
                        },
                        Cmp {
                            dest: failed,
                            lhs,
                            rhs,
                            op: MirCmpOp::Eq,
                            ty: MirTy::I64,
                        },
                    ] = b.insts.as_slice()
                    else {
                        return None;
                    };
                    let Some(Terminator::Br {
                        cond,
                        taken,
                        not_taken,
                    }) = b.term
                    else {
                        return None;
                    };
                    if raw != dest
                        || lhs != raw
                        || rhs != z
                        || cond != *failed
                        || taken == not_taken
                        || !matches!(
                            f.blocks[taken.index()].insts.as_slice(),
                            [
                                String { .. },
                                KeepAlive { .. },
                                Panic { explicit: true, .. }
                            ]
                        )
                    {
                        return None;
                    }
                }
                Const { .. }
                | Bin { .. }
                | Cmp { .. }
                | Phi { .. }
                | String { .. }
                | Panic { .. }
                | LoadStatic { .. }
                    if !i.operands().contains(&owner) => {}
                KeepAlive { value, .. } if *value == owner => (),
                _ => return None,
            }
        }
        let t = b.term.as_ref()?;
        if !matches!(
            t,
            Terminator::Br { .. } | Terminator::Jump { .. } | Terminator::Unreachable
        ) || t.successors().any(|s| s.index() <= b.id.index())
            || t.uses().any(|v| v == owner)
        {
            return None;
        }
    }
    pointer.filter(|v| Some(*v) == terminal)
}

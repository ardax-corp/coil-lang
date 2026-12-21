//! Stack-promote a complete constructor with an independently produced
//! text vector. Only direct calls can borrow the resulting unique place.
//! No heap identity, deferred destructor or mutable vector alias escapes.
use super::*;
use managed::Field;

enum Init {
    Rows(Label),
    Stream(i64),
    Clock,
}
pub(super) struct Plan {
    inputs: Vec<Kind>,
    init: Vec<Init>,
    pub fields: Vec<Field>,
}
fn plan(f: &MirFunc, registry: &Registry) -> Option<Plan> {
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    if f.cleanup.is_some()
        || f.ret_ty != Some(MirTy::HeapRef)
        || f.ret_hi_ty.is_some()
        || !f.ret_more_tys.is_empty()
    {
        return None;
    }
    let pos = b.insts.iter().position(|i| matches!(i, Alloc { .. }))?;
    let [
        Alloc {
            kind: MirAllocKind::Object { type_id, nfields },
            elems,
            kinds,
            dest: raw,
        },
        GcBarrier {
            dest: obj,
            object,
            kind: MirGcKind::Safepoint,
        },
        stores @ ..,
    ] = &b.insts[pos..]
    else {
        return None;
    };
    if raw != object
        || !elems.is_empty()
        || !returns(b, *obj)
        || common::is_record_type_id(*type_id)
        || registry.has_drop(*type_id)
        || !(1..=common::PACKED_KIND_WORDS).contains(&(*nfields as usize))
    {
        return None;
    }
    let mut values = BTreeMap::new();
    let mut inputs = vec![];
    for (k, v) in f.params.iter().enumerate() {
        match f.ty(*v) {
            MirTy::HeapRef => inputs.push(Kind::Text),
            MirTy::I64 | MirTy::Bool => {
                inputs.push(Kind::Word);
                values.insert(*v, Field::Bound(k, Kind::Word));
            }
            _ => return None,
        }
    }
    let mut init = vec![];
    for i in &b.insts[..pos] {
        let index = inputs.len() + init.len();
        let field = match i {
            Const {
                c: MirConst::I64(n),
                ..
            } => Field::Scalar(*n),
            Call {
                target,
                args,
                dest_hi: None,
                dest_more,
                ..
            } if args.is_empty() && dest_more.is_empty() && f.ty(i.dest()) == MirTy::HeapRef => {
                init.push(Init::Rows(*target));
                Field::Bound(index, Kind::Rows)
            }
            HostInvoke {
                args,
                dest_hi: None,
                layout: 0,
                ..
            } if args.is_empty() && (host(i, "stderr") || host(i, "stdout")) => {
                init.push(Init::Stream(if host(i, "stderr") { 2 } else { 1 }));
                Field::Bound(index, Kind::Stream)
            }
            HostInvoke {
                args,
                dest_hi: None,
                layout: 0,
                ..
            } if args.is_empty() && host(i, "clock_mono_nanos") => {
                init.push(Init::Clock);
                Field::Bound(index, Kind::Word)
            }
            _ => return None,
        };
        values.insert(i.dest(), field);
    }
    if !init.iter().any(|i| matches!(i, Init::Rows(_))) {
        return None;
    }
    let mut fields = vec![];
    for i in stores {
        match i {
            HostInvoke {
                dest,
                args,
                dest_hi: None,
                ..
            } if host(i, "string_keep") && args.len() == 1 => {
                let k = f.params.iter().position(|v| *v == args[0])?;
                if inputs[k] != Kind::Text {
                    return None;
                }
                values.insert(*dest, Field::Input(k));
            }
            HeapFieldStore {
                object,
                index,
                value,
                scalar,
                owned: None,
                ..
            } if object == obj && *index as usize == fields.len() => {
                let field = values.remove(value)?;
                if *scalar != matches!(field, Field::Scalar(_) | Field::Bound(_, Kind::Word)) {
                    return None;
                }
                fields.push(field);
            }
            _ => return None,
        }
    }
    if !values.is_empty()
        || fields.len() != *nfields as usize
        || !fields.iter().any(|x| matches!(x, Field::Input(_)))
        || common::pack_word_kinds(fields.iter().map(|x| {
            if matches!(x, Field::Scalar(_) | Field::Bound(_, Kind::Word)) {
                common::WORD_SCALAR
            } else {
                common::WORD_POINTER
            }
        })) != *kinds
    {
        return None;
    }
    Some(Plan {
        inputs,
        init,
        fields,
    })
}

impl Plan {
    #[allow(clippy::too_many_arguments)]
    pub fn arguments(
        &self,
        pool: &mut Pool<'_>,
        bodies: &[NativeBody],
        kinds: &[Kind],
        args: &[ValueId],
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
        views: &mut Views,
    ) -> Option<Vec<ValueId>> {
        if kinds != self.inputs {
            return None;
        }
        let mut actual = args.to_vec();
        for init in &self.init {
            actual.push(match init {
                Init::Rows(label) => {
                    let kind = pool.function(*label, vec![], vec![], bodies)?;
                    if !matches!(kind, Kind::IndependentRows | Kind::Vector | Kind::Rows) {
                        return None;
                    }
                    let slot = views.slot(types);
                    let dest = fresh(types);
                    out.push(Call {
                        dest,
                        target: *label,
                        dest_hi: None,
                        dest_more: vec![],
                        args: vec![slot],
                    });
                    dest
                }
                Init::Stream(n) => constant(types, out, *n),
                Init::Clock => {
                    pool.wall_time = true;
                    let zero = constant(types, out, 0);
                    let v = fresh(types);
                    out.push(direct_with_word(v, "rf_mono_nanos", &[], zero));
                    v
                }
            });
        }
        Some(actual)
    }
}

// Only a unique Cow followed by its safepoint and a dead clear of
// the old binding can forward the place. Check all loop predecessors,
// including late ones, before substituting any aliases.
fn collapse(f: &mut MirFunc, root: ValueId) -> Option<()> {
    let mut ids = BTreeSet::from([root]);
    let mut remove = BTreeSet::new();
    loop {
        let before = ids.len();
        for b in &f.blocks {
            for (n, i) in b.insts.iter().enumerate() {
                match i {
                    Phi {
                        dest,
                        args,
                        ty: MirTy::HeapRef,
                    } if args.iter().any(|(_, v)| ids.contains(v)) => {
                        ids.insert(*dest);
                    }
                    Cow {
                        src,
                        dest,
                        unique: true,
                        field: None,
                    } if ids.contains(src) => {
                        let [
                            GcBarrier {
                                object,
                                dest: v,
                                kind: MirGcKind::Safepoint,
                            },
                            ClearWord { dest: z, value },
                            ..,
                        ] = &b.insts[n + 1..]
                        else {
                            return None;
                        };
                        if object != dest || value != src {
                            return None;
                        }
                        ids.insert(*v);
                        remove.extend([*dest, *v, *z]);
                    }
                    _ => {}
                }
            }
        }
        if before == ids.len() {
            break;
        }
    }
    for b in &f.blocks {
        if b.term.as_ref()?.uses().any(|v| ids.contains(&v)) {
            return None;
        }
        for i in &b.insts {
            match i {
                Phi { dest, args, .. } if ids.contains(dest) => {
                    if !args.iter().all(|(_, v)| ids.contains(v)) {
                        return None;
                    }
                    remove.insert(*dest);
                }
                _ if remove.contains(&i.dest()) => {}
                Call { args, .. }
                    if args.first().is_some_and(|v| ids.contains(v))
                        && !args[1..].iter().any(|v| ids.contains(v)) => {}
                _ if i.operands().iter().any(|v| ids.contains(v)) => return None,
                _ => {}
            }
        }
    }
    // A unique-write request is not proof that the old binding has
    // no readers. Follow the single live receiver on every CFG edge.
    let (start, _) = f.def_of(root)?;
    let mut work = vec![(start, root)];
    let mut seen = BTreeSet::new();
    while let Some((id, mut current)) = work.pop() {
        if !seen.insert((id, current)) {
            continue;
        }
        let b = &f.blocks[id.index()];
        for (n, i) in b.insts.iter().enumerate() {
            match i {
                Cow { src, .. } if ids.contains(src) => {
                    if *src != current {
                        return None;
                    }
                    current = b.insts[n + 1].dest();
                }
                Call { args, .. }
                    if args
                        .first()
                        .is_some_and(|v| ids.contains(v) && *v != current) =>
                {
                    return None;
                }
                _ => {}
            }
        }
        for next in b.term.as_ref()?.successors() {
            let mut incoming = None;
            for inst in &f.blocks[next.index()].insts {
                if let Phi { dest, args, .. } = inst
                    && ids.contains(dest)
                    && (incoming.replace(*dest).is_some()
                        || args
                            .iter()
                            .filter(|(from, _)| *from == id)
                            .map(|(_, v)| *v)
                            .ne([current]))
                {
                    return None;
                }
            }
            work.push((next, incoming.unwrap_or(current)));
        }
    }
    for b in &mut f.blocks {
        b.insts.retain(|i| !remove.contains(&i.dest()));
    }
    f.map_values(|v| if ids.contains(&v) { root } else { v });
    f.verify().ok()?;
    f.verify_dominance().ok()?;
    Some(())
}
pub(super) fn prepare(
    f: &mut MirFunc,
    bodies: &[NativeBody],
    registry: &Registry,
) -> Option<BTreeMap<ValueId, Plan>> {
    let mut plans = BTreeMap::new();
    for b in &f.blocks {
        for i in &b.insts {
            if let Call {
                dest,
                target,
                args,
                dest_hi: None,
                dest_more,
            } = i
                && dest_more.is_empty()
                && f.ty(*dest) == MirTy::HeapRef
                && args.iter().any(|v| f.ty(*v) == MirTy::HeapRef)
                && args
                    .iter()
                    .any(|v| matches!(f.ty(*v), MirTy::Bool | MirTy::I64))
                && let Some(callee) = bodies.iter().find(|w| w.entry == Some(*target))
                && let Some(plan) = plan(&callee.mir, registry)
            {
                // One owner per invocation. Re-entering the constructor
                // could overwrite a slot still referenced by a projection.
                let mut pending: Vec<_> = b.term.as_ref()?.successors().collect();
                let mut seen = BTreeSet::new();
                while let Some(next) = pending.pop() {
                    if next == b.id {
                        return None;
                    }
                    if seen.insert(next) {
                        pending.extend(f.blocks[next.index()].term.as_ref()?.successors());
                    }
                }
                plans.insert(*dest, plan);
            }
        }
    }
    for &id in plans.keys() {
        collapse(f, id)?;
    }
    Some(plans)
}

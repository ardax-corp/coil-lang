//! Inline a pure, complete field initializer into its caller's frame.
//! Each text field has its own cleanup slot, armed before the next copy.
//! The addressable record contains borrows only. Neither the record nor
//! references to its fields can escape an owning invocation.
use super::*;

#[derive(Clone, Copy)]
pub(super) enum Field {
    Text,
    Input(usize),
    Bound(usize, Kind),
    Literal(u32),
    Empty,
    // An inline empty pointer array does not establish its element type.
    // Only a length projection is supported.
    Vacant,
    ZeroWords(usize),
    Data(Kind, Option<(Label, i64)>),
    Scalar(i64),
    Nested(u32),
    Number(MirTy),
}

pub(super) fn constructor(
    f: &MirFunc,
    bodies: &[NativeBody],
    registry: &Registry,
    params: &[Kind],
) -> Option<Vec<Field>> {
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    if f.cleanup.is_some()
        || f.ret_ty != Some(MirTy::HeapRef)
        || f.params.len() != params.len()
        || params.iter().any(|p| *p != Kind::Text)
    {
        return None;
    }
    let pos = b.insts.iter().position(|i| {
        matches!(
            i,
            Alloc {
                kind: MirAllocKind::Object { .. },
                ..
            }
        )
    })?;
    let [
        Alloc {
            dest: raw,
            kind: MirAllocKind::Object { type_id, nfields },
            elems,
            kinds,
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
        || registry.has_drop(*type_id)
        || !(1..=common::PACKED_KIND_WORDS).contains(&(*nfields as usize))
    {
        return None;
    }
    let mut values = BTreeMap::new();
    let mut seeded = false;
    let mut prefix = b.insts[..pos].iter();
    while let Some(i) = prefix.next() {
        if let Alloc {
            kind: MirAllocKind::Array,
            dest,
            elems,
            kinds,
        } = i
        {
            let GcBarrier {
                object,
                dest: v,
                kind: MirGcKind::Safepoint,
            } = prefix.next()?
            else {
                return None;
            };
            if object != dest || !params.is_empty() {
                return None;
            }
            let field = if elems.is_empty()
                && *kinds == common::PackedKinds::from(common::WORD_POINTER)
            {
                Field::Vacant
            } else if !elems.is_empty() && *kinds == common::PackedKinds::from(common::WORD_SCALAR)
            {
                // Every element must be a distinct literal zero. Reject
                // aliases and preserve all effects in the prefix.
                for e in elems {
                    if f.ty(*e) != MirTy::I64 || !matches!(values.remove(e), Some(Field::Scalar(0)))
                    {
                        return None;
                    }
                }
                Field::ZeroWords(elems.len())
            } else {
                return None;
            };
            values.insert(*v, field);
            continue;
        }
        let field = match i {
            String { idx, .. } => Field::Literal(*idx),
            Const {
                c: MirConst::I64(n),
                ..
            } => Field::Scalar(*n),
            Const {
                c: MirConst::Bool(n),
                ..
            } => Field::Scalar(i64::from(*n)),
            Call {
                target,
                args,
                dest_hi: None,
                dest_more,
                ..
            } if dest_more.is_empty() && args.is_empty() => match empty_view(*target, bodies)? {
                Kind::Vector => Field::Empty,
                layout @ (Kind::Packed | Kind::Words) => Field::Data(layout, None),
                _ => return None,
            },
            // One initializer may allocate a scalar vector from a constant.
            // Empty views and literals must not reorder any other calls.
            Call {
                target,
                args,
                dest_hi: None,
                dest_more,
                dest,
            } if !seeded
                && params.is_empty()
                && args.len() == 1
                && dest_more.is_empty()
                && f.ty(*dest) == MirTy::HeapRef
                && f.ty(args[0]) == MirTy::I64 =>
            {
                let Field::Scalar(n) = values.remove(&args[0])? else {
                    return None;
                };
                seeded = true;
                Field::Data(Kind::Words, Some((*target, n)))
            }
            _ => return None,
        };
        values.insert(i.dest(), field);
    }
    let mut result = vec![];
    for i in stores {
        match i {
            HostInvoke {
                dest,
                dest_hi: None,
                args,
                layout: 0,
                ..
            } if host(i, "string_keep") && args.len() == 1 => {
                values.insert(
                    *dest,
                    Field::Input(f.params.iter().position(|v| *v == args[0])?),
                );
            }
            HeapFieldStore {
                object,
                index,
                value,
                scalar,
                owned: None,
                ..
            } if object == obj && *index as usize == result.len() => {
                let field = values.remove(value)?;
                if matches!(field, Field::Scalar(_)) != *scalar {
                    return None;
                }
                result.push(field);
            }
            _ => return None,
        }
    }
    if params.is_empty()
        && result.iter().any(|x| matches!(x, Field::Literal(_)))
        && !common::is_record_type_id(*type_id)
    {
        return None;
    }
    if !values.is_empty()
        || result.len() != *nfields as usize
        || !(params.is_empty()
            && result.iter().all(|x| {
                matches!(
                    x,
                    Field::Scalar(_)
                        | Field::Literal(_)
                        | Field::Empty
                        | Field::Vacant
                        | Field::ZeroWords(_)
                        | Field::Data(..)
                )
            })
            || result.len() >= 2 && result.iter().any(|x| matches!(x, Field::Input(_))))
        || common::pack_word_kinds(result.iter().map(|x| {
            if matches!(x, Field::Scalar(_)) {
                common::WORD_SCALAR
            } else {
                common::WORD_POINTER
            }
        })) != *kinds
    {
        return None;
    }
    Some(result)
}

pub(super) fn construct(
    pool: &mut Pool<'_>,
    fields: &[Field],
    types: &mut Vec<MirTy>,
    out: &mut Vec<MirInst>,
    views: &mut Views,
    dest: ValueId,
    args: &[ValueId],
) -> Option<()> {
    // Existing one-lane table layout and Cranelift addressable_words.
    let mut words = vec![
        constant(types, out, fields.len() as i64),
        constant(types, out, 1),
    ];
    for field in fields {
        let input = match *field {
            Field::Text | Field::Nested(_) | Field::Number(_) => return None,
            Field::Scalar(n) => {
                words.push(constant(types, out, n));
                continue;
            }
            Field::ZeroWords(length) => {
                let slot = views.slot(types);
                let count = constant(types, out, i64::try_from(length).ok()?);
                out.push(direct(
                    fresh(types),
                    "coil_bootstrap_rf_zero_words",
                    &[slot, count],
                ));
                words.push(slot);
                continue;
            }
            Field::Data(_, seed) => {
                let slot = views.slot(types);
                if let Some((target, n)) = seed {
                    let size = constant(types, out, n);
                    out.push(Call {
                        target,
                        dest: fresh(types),
                        args: vec![size, slot],
                        dest_hi: None,
                        dest_more: vec![],
                    });
                }
                words.push(slot);
                continue;
            }
            Field::Empty | Field::Vacant => {
                words.push(views.slot(types));
                continue;
            }
            Field::Bound(i, _) => {
                words.push(*args.get(i)?);
                continue;
            }
            Field::Input(i) => *args.get(i)?,
            Field::Literal(idx) => {
                let v = fresh(types);
                pool.literal(types, out, v, idx)?;
                v
            }
        };
        let owner = views.watch_slot(types);
        let zero = constant(types, out, 0);
        let end = constant(types, out, i64::MAX);
        let copy = fresh(types);
        out.push(direct(copy, "coil_bootstrap_rf_slice", &[input, zero, end]));
        let value = fresh(types);
        out.push(direct(value, "rf_require", &[copy]));
        out.push(direct(
            fresh(types),
            "coil_bootstrap_rf_replace",
            &[owner, value],
        ));
        words.push(value);
    }
    out.push(direct(dest, "rf_record", &words));
    Some(())
}

// Build a read-only parent frame with borrowed pointers to the current
// invocation's existing child frames. No child acquires a second owner.
pub(super) struct NestedFrame<'a> {
    pub uses: &'a [usize],
    pub objects: &'a mut BTreeMap<ValueId, (u32, usize)>,
    pub packed: &'a BTreeSet<ValueId>,
    pub constants: &'a BTreeMap<ValueId, i64>,
    pub params: &'a [ValueId],
}

pub(super) fn nested(
    frame: NestedFrame<'_>,
    allocation: &MirInst,
    tail: &[MirInst],
    types: &mut Vec<MirTy>,
    out: &mut Vec<MirInst>,
) -> Option<(ValueId, Vec<Field>)> {
    let NestedFrame {
        uses,
        objects,
        packed,
        constants,
        params,
    } = frame;
    let Alloc {
        dest: raw,
        kind: MirAllocKind::Object { nfields, .. },
        kinds: layout,
        ..
    } = allocation
    else {
        return None;
    };
    let count = *nfields as usize;
    let [
        GcBarrier {
            object,
            dest: parent,
            kind: MirGcKind::Safepoint,
        },
        stores @ ..,
    ] = tail
    else {
        return None;
    };
    if object != raw || uses[raw.index()] != 1 || count > common::PACKED_KIND_WORDS || count == 0 {
        return None;
    }
    let mut shape = Vec::with_capacity(count);
    let mut words = vec![constant(types, out, count as i64), constant(types, out, 1)];
    for (slot, i) in stores.get(..count)?.iter().enumerate() {
        let HeapFieldStore {
            object,
            index,
            value,
            scalar,
            owned: None,
            dest,
        } = i
        else {
            return None;
        };
        if object != parent || *index as usize != slot || uses[dest.index()] != 0 {
            return None;
        }
        let field = if *scalar && types[value.index()] == MirTy::I64 {
            Field::Scalar(*constants.get(value)?)
        } else if !*scalar
            && types[value.index()] == MirTy::HeapRef
            && uses[value.index()] == 1
            && !params.contains(value)
        {
            if packed.contains(value) {
                Field::Data(Kind::Packed, None)
            } else {
                let (key, 1) = objects.remove(value)? else {
                    return None;
                };
                Field::Nested(key)
            }
        } else {
            return None;
        };
        shape.push(field);
        words.push(*value);
    }
    let kinds = common::pack_word_kinds(shape.iter().map(|f| {
        if matches!(f, Field::Scalar(_)) {
            common::WORD_SCALAR
        } else {
            common::WORD_POINTER
        }
    }));
    if !shape.iter().any(|f| matches!(f, Field::Nested(_))) || *layout != kinds {
        return None;
    }
    out.push(direct(*parent, "rf_record", &words));
    Some((*parent, shape))
}

// Repeated, fully initialized scalar records have frame lifetime. Every
// invocation gets independent storage, including its zero-filled views.
pub(super) fn repeated(
    fields: &[Field],
    types: &mut Vec<MirTy>,
    out: &mut Vec<MirInst>,
    views: &mut Views,
    dest: ValueId,
) -> Option<()> {
    let mut mask = 0;
    for (i, field) in fields.iter().enumerate() {
        match field {
            Field::Scalar(_) => (),
            Field::ZeroWords(_) => mask |= 1i64 << i,
            _ => return None,
        }
    }
    let ptr = views.record(types, out, fields.len(), mask)?;
    for (i, field) in fields.iter().enumerate() {
        let index = constant(types, out, i as i64);
        match *field {
            Field::Scalar(n) => {
                let value = constant(types, out, n);
                out.push(direct(fresh(types), "rf_set_lane", &[ptr, index, value]));
            }
            Field::ZeroWords(length) => {
                let lane = constant(types, out, -1);
                let slot = fresh(types);
                out.push(direct(slot, "rf_lane", &[ptr, index, lane]));
                let n = constant(types, out, i64::try_from(length).ok()?);
                out.push(direct(
                    fresh(types),
                    "coil_bootstrap_rf_zero_words",
                    &[slot, n],
                ));
            }
            _ => return None,
        }
    }
    out.push(cleanup::copy(dest, ptr));
    Some(())
}

// Resolve homogeneous local record vectors before lowering. Include all
// phi and copy aliases in both directions, including the next iteration.
// Only an empty literal may seed the component. Calls, returns and stores
// cannot capture a borrowed pointer to a frame-owned node.
pub(super) fn record_rows(
    f: &MirFunc,
    records: &BTreeMap<ValueId, u32>,
    failure: &mut std::string::String,
) -> Option<BTreeMap<ValueId, u32>> {
    let mut rows = BTreeMap::new();
    if records.is_empty() {
        return Some(rows);
    }
    let mut links: BTreeMap<ValueId, Vec<ValueId>> = BTreeMap::new();
    let mut roots = BTreeSet::new();
    let mut pending = Vec::new();
    for b in &f.blocks {
        for i in &b.insts {
            let dest = i.dest();
            let mut link = |source| {
                links.entry(source).or_default().push(dest);
                links.entry(dest).or_default().push(source);
            };
            match i {
                Phi {
                    args,
                    ty: MirTy::HeapRef,
                    ..
                } => {
                    for (_, v) in args {
                        link(*v)
                    }
                }
                GcBarrier { object, .. } => link(*object),
                Cow {
                    src, field: None, ..
                } => link(*src),
                ArrayPush { array, value, .. } => {
                    link(*array);
                    if let Some(key) = records.get(value) {
                        pending.push((*array, *key));
                    }
                }
                Alloc {
                    kind: MirAllocKind::Array,
                    elems,
                    kinds,
                    ..
                } if elems.is_empty()
                    && *kinds == common::PackedKinds::from(common::WORD_POINTER) =>
                {
                    roots.insert(dest);
                }
                _ => (),
            }
        }
    }
    while let Some((v, key)) = pending.pop() {
        if let Some(old) = rows.insert(v, key) {
            if old != key {
                return None;
            }
            continue;
        }
        pending.extend(links.get(&v).into_iter().flatten().map(|&a| (a, key)));
    }
    if f.params.iter().any(|v| rows.contains_key(v)) {
        return None;
    }
    for b in &f.blocks {
        if b.term.as_ref()?.uses().any(|v| rows.contains_key(&v)) {
            return None;
        }
        for i in &b.insts {
            if !rows.contains_key(&i.dest()) && !i.operands().iter().any(|v| rows.contains_key(v)) {
                continue;
            }
            match i {
                Alloc { dest, .. } if roots.contains(dest) => (),
                ArrayPush {
                    array,
                    value,
                    owned: None,
                    ..
                } if rows.contains_key(array) && rows.get(array) == records.get(value) => {
                    // Never insert the same node on two visits to a push.
                    if !b
                        .insts
                        .iter()
                        .any(|i| matches!(i,Call{dest,..} if dest==value))
                    {
                        return None;
                    }
                }
                Phi {
                    ty: MirTy::HeapRef, ..
                }
                | GcBarrier { .. }
                | Cow { field: None, .. }
                | ClearWord { .. }
                | ArrayLen { .. } => (),
                Index { array, dest, .. }
                    if rows.contains_key(array) && f.ty(*dest) == MirTy::HeapRef => {}
                Call { args, .. } if args.len() == 1 && rows.contains_key(&args[0]) => (),
                ExternCall { sig, args, .. } => {
                    // Only the post-Cow SSA name can be read after native
                    // mutation. No earlier element loan may survive it.
                    let mut values = args.iter().filter(|v| rows.contains_key(v));
                    let row = *values.next()?;
                    // An index may observe only the new name and only
                    // after the synchronous call. Reject pre-call loans.
                    if b.insts
                        .iter()
                        .take_while(|op| op.dest() != i.dest())
                        .any(|op| matches!(op,Index{array,..} if *array==row))
                    {
                        return None;
                    }
                    if values.next().is_some()
                        || f.blocks
                            .iter()
                            .flat_map(|b| &b.insts)
                            .any(|inst| match inst {
                                Index { array, .. } => rows.contains_key(array) && *array != row,
                                ExternCall { dest, args, .. } => {
                                    *dest != i.dest() && args.iter().any(|v| rows.contains_key(v))
                                }
                                _ => false,
                            })
                    {
                        *failure = format!(
                            "{} requires exclusive record storage for {}",
                            f.name, sig.symbol
                        );
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }
    Some(rows)
}

// The archive provides declaration order and offsets. The native signature
// independently describes the flattened image. Only accept a matching
// layout and a complete unsigned integer/inline-array factory.
pub(super) fn image_plan(
    layouts: &[common::CStructLayout],
    id: u32,
    native: &compiler::native_mir::MirCStruct,
    fields: &[Field],
) -> Option<Vec<i64>> {
    use common::tag;
    let layout = layouts.get(id as usize)?;
    if layout.size == 0
        || layout.align > 8
        || layout.size != native.size
        || layout.align != native.align
        || layout.fields.len() != fields.len()
        || layout.offsets.len() != fields.len()
        || common::flat_c_struct_fields(layouts, id)? != native.fields
    {
        return None;
    }
    let stride = i64::from(layout.size);
    let mut plan = vec![stride, (i64::MAX - 40) / stride, fields.len() as i64];
    let mut lanes: Vec<_> = layout.fields.iter().zip(&layout.offsets).collect();
    lanes.sort_by_key(|((name, _), _)| name);
    for (((_, code), offset), field) in lanes.into_iter().zip(fields) {
        let (ty, aux) = common::decode_tag_operand(*code);
        let (elem, n) = match (ty, field) {
            (tag::ARRAY, Field::ZeroWords(len)) => {
                let (elem, n) = common::decode_array_aux(aux);
                if n == 0 || n as usize != *len {
                    return None;
                }
                (elem, n)
            }
            (_, Field::Scalar(_)) if aux == 0 => (ty, 0),
            _ => return None,
        };
        if !matches!(elem, tag::UINT8 | tag::UINT16 | tag::UINT32 | tag::UINT64) {
            return None;
        }
        let width = common::sized_int_bytes(elem)? as i64;
        if i64::from(*offset) + width * i64::from(n.max(1)) > stride {
            return None;
        }
        plan.extend([i64::from(*offset), width, i64::from(n)]);
    }
    Some(plan)
}

// A flat, fully initialized record can be published into the caller's
// addressable frame. Each managed field has an independent caller watch.
// Refuse foreign layouts, destructors and incomplete or overlapping stores.
pub(super) struct Returned {
    pub consumed: usize,
    pub value: ValueId,
    pub fields: Vec<Field>,
    pub sources: Vec<ValueId>,
}

impl Returned {
    pub fn inspect(
        alloc: &MirInst,
        rest: &[MirInst],
        uses: &[usize],
        types: &[MirTy],
        registry: &Registry,
    ) -> Option<Self> {
        let Alloc {
            dest: raw,
            kind: MirAllocKind::Object { type_id, nfields },
            elems,
            kinds,
        } = alloc
        else {
            return None;
        };
        let [
            GcBarrier {
                dest: value,
                object,
                kind: MirGcKind::Safepoint,
            },
            stores @ ..,
        ] = rest
        else {
            return None;
        };
        if !elems.is_empty()
            || registry.has_drop(*type_id)
            || common::is_record_type_id(*type_id)
            || object != raw
            || uses[raw.index()] != 1
            || uses[value.index()] <= *nfields as usize
            || *nfields as usize > common::PACKED_KIND_WORDS
        {
            return None;
        }
        let mut fields = Vec::new();
        let mut sources = Vec::new();
        let mut stores = stores.iter().peekable();
        for slot in 0..*nfields as usize {
            let mut keep = None;
            if let Some(
                inst @ HostInvoke {
                    dest,
                    args,
                    dest_hi: None,
                    ..
                },
            ) = stores.peek().copied()
                && host(inst, "string_keep")
                && uses[dest.index()] == 1
                && args.len() == 1
            {
                keep = Some((*dest, args[0]));
                stores.next();
            }
            let inst = stores.next()?;
            let HeapFieldStore {
                dest,
                object,
                index,
                scalar,
                value: src,
                owned: None,
            } = inst
            else {
                return None;
            };
            if uses[dest.index()] != 0 || object != value || *index as usize != slot {
                return None;
            }
            // A single-use keep immediately before the store transfers its
            // source. publish moves a pending owner or copies a borrowed one.
            let src = match keep {
                Some((id, ref input)) if !scalar && id == *src => input,
                None => src,
                _ => return None,
            };
            let field = match (*scalar, types[src.index()]) {
                (true, ty @ (MirTy::I64 | MirTy::Bool)) => Field::Number(ty),
                (false, MirTy::HeapRef) => Field::Text,
                _ => return None,
            };
            fields.push(field);
            sources.push(*src);
        }
        if !fields.iter().any(|f| matches!(f, Field::Text))
            || *kinds
                != common::pack_word_kinds(fields.iter().map(|f| {
                    if matches!(f, Field::Text) {
                        common::WORD_POINTER
                    } else {
                        common::WORD_SCALAR
                    }
                }))
        {
            return None;
        }
        Some(Self {
            consumed: rest.len() - stores.len(),
            value: *value,
            fields,
            sources,
        })
    }

    pub fn publish(
        &self,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
        borrowed: &BTreeSet<ValueId>,
        owned: &mut BTreeSet<ValueId>,
        local: Option<&mut Views>,
    ) -> Option<Vec<ValueId>> {
        let slots = if let Some(views) = local {
            destination(&self.fields, types, out, views)
        } else {
            let owners = self
                .fields
                .iter()
                .filter(|f| matches!(f, Field::Text))
                .count();
            (0..=owners).map(|_| fresh(types)).collect()
        };
        let frame = slots[0];
        let mut watches = slots.iter().skip(1);
        // Arm all pending moves before the first fallible borrowed copy.
        for (&src, field) in self.sources.iter().zip(&self.fields).rev() {
            if matches!(field, Field::Text) && owned.contains(&src) {
                watch(types, out, src);
            }
        }
        for (index, (&src, field)) in self.sources.iter().zip(&self.fields).enumerate() {
            let mut word = src;
            if matches!(field, Field::Text) {
                let owner = *watches.next()?;
                if owned.remove(&src) {
                    out.push(direct(fresh(types), "rf_disarm", &[src]));
                } else if borrowed.contains(&src) {
                    word = fresh(types);
                    clone_text(types, out, src, word);
                } else {
                    return None;
                }
                out.push(direct(
                    fresh(types),
                    "coil_bootstrap_rf_replace",
                    &[owner, word],
                ));
            }
            let at = constant(types, out, index as i64);
            out.push(direct(fresh(types), "rf_set_lane", &[frame, at, word]));
        }
        if !owned.is_empty() {
            return None;
        }
        out.push(cleanup::copy(self.value, frame));
        Some(slots)
    }
}

pub(super) fn destination(
    fields: &[Field],
    types: &mut Vec<MirTy>,
    out: &mut Vec<MirInst>,
    views: &mut Views,
) -> Vec<ValueId> {
    let zero = constant(types, out, 0);
    let mut args = vec![snapshot::frame(types, out, vec![zero; fields.len()])];
    for f in fields {
        if matches!(f, Field::Text) {
            args.push(views.watch_slot(types));
        }
    }
    args
}

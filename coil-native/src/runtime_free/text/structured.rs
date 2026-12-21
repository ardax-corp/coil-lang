//! Flat payloads use the compiler's packed kinds and existing wide-result ABI.
//! A text lane is always owned at a call boundary, even for a borrowed field.
//! No stack address is part of the result.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime_free) enum Form {
    Raw,
    Unit,
    Integer,
    Text,
    ScalarRecord(MirTy),
    Snapshot(u32),
    Rows,
    Words,
    VariantText,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime_free) struct Shape {
    pub(super) form: Form,
    width: usize,
    texts: u16,
    variant: bool,
}
impl Shape {
    pub(super) fn is_variant(self) -> bool {
        self.variant
    }
    pub(super) fn mapped(self) -> bool {
        matches!(self.form, Form::Snapshot(_))
            && self.width == 1
            && self.texts == 1
            && !self.variant
    }
    fn offset(self) -> usize {
        match self.form {
            Form::Raw => 0,
            Form::Unit => 1,
            Form::VariantText
            | Form::Rows
            | Form::Words
            | Form::Text
            | Form::Integer
            | Form::ScalarRecord(_)
            | Form::Snapshot(_) => 2,
        }
    }
    fn text(self, i: usize) -> bool {
        self.texts & (1 << i) != 0
    }
    fn mode(mut self, form: Form) -> Self {
        self.form = form;
        self
    }
    pub(super) fn local_variant(i: &MirInst) -> bool {
        matches!(i, Alloc {kind:MirAllocKind::Enum{tag},..} if *tag!=common::PRODUCT_TAG)
            && Self::allocated(i).is_some()
    }
    // A split integer Result may have a tagged error carrying one text.
    // Fieldless siblings have the same ABI with an absent owner lane.
    fn message(i: &MirInst, empty: bool) -> Option<Self> {
        let Alloc {
            kind: MirAllocKind::Enum { tag },
            elems,
            kinds,
            ..
        } = i
        else {
            return None;
        };
        (*tag != common::PRODUCT_TAG
            && ((elems.len() == 1 && *kinds == common::WORD_POINTER as u32)
                || (empty && elems.is_empty() && *kinds == 0)))
            .then_some(Self {
                form: Form::Raw,
                width: 2,
                texts: 2,
                variant: true,
            })
    }
    fn allocated(i: &MirInst) -> Option<Self> {
        let Alloc {
            kind, elems, kinds, ..
        } = i
        else {
            return None;
        };
        let (width, variant) = match kind {
            MirAllocKind::Enum {
                tag: common::PRODUCT_TAG,
            } if elems.len() == 3
                && *kinds == common::pack_word_kinds([common::WORD_POINTER; 3]) =>
            {
                (3, false)
            }
            MirAllocKind::Enum { .. }
                if (2..=3).contains(&elems.len())
                    && *kinds
                        == common::pack_word_kinds(elems.iter().map(|_| common::WORD_SCALAR)) =>
            {
                (elems.len() + 1, true)
            }
            MirAllocKind::Object { nfields, .. }
                if elems.is_empty() && (2..=4).contains(nfields) =>
            {
                (*nfields as usize, false)
            }
            _ => return None,
        };
        let mut texts = 0u16;
        if !variant {
            for k in 0..width {
                match common::packed_word_kind(*kinds, k) {
                    common::WORD_POINTER => texts |= 1 << k,
                    common::WORD_SCALAR => (),
                    _ => return None,
                }
            }
            if texts == 0 || (width == 2 && texts.count_ones() != 1) {
                return None;
            }
        }
        Some(Self {
            form: Form::Raw,
            width,
            texts,
            variant,
        })
    }
}

// A hint chooses which proof to attempt. The constructor and *each* returned
// arm are checked again, including against the callee's actual lowered shape.
pub(super) fn hint(f: &MirFunc, bodies: &[NativeBody], depth: usize) -> Option<Shape> {
    let form = match (f.ret_ty?, f.ret_hi_ty) {
        (MirTy::HeapRef, None) => Form::Raw,
        (MirTy::NicheOpt, None) => Form::Unit,
        (MirTy::NicheRes, None) => {
            // The success arm may contain a single scalar record. Treat
            // this only as a hint and validate every constructor below.
            snapshot::hint(f, bodies)
                .map(Form::Snapshot)
                .or_else(|| {
                    f.blocks.iter().find_map(|b| {
                        let [
                            ..,
                            HeapFieldStore {
                                object,
                                value,
                                index: 0,
                                scalar: true,
                                ..
                            },
                            Cast {
                                src,
                                to: MirTy::NicheRes,
                                kind: MirCastKind::Word,
                                ..
                            },
                        ] = b.insts.as_slice()
                        else {
                            return None;
                        };
                        let ty = match f.types[value.index()] {
                            // Only a checked integer success may specialize this
                            // ambiguous low lane. scalar_return proves its origin.
                            MirTy::MaybeObj => MirTy::I64,
                            ty => ty,
                        };
                        (object == src).then_some(Form::ScalarRecord(ty))
                    })
                })
                .unwrap_or(Form::Text)
        }
        (MirTy::I64, Some(MirTy::I64)) => Form::Integer,
        _ => return None,
    };
    if depth == 0 {
        return None;
    }
    for b in &f.blocks {
        let Some(Terminator::Return {
            lo: Some(mut v), ..
        }) = b.term
        else {
            continue;
        };
        for _ in 0..8 {
            let Some(i) = f
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .find(|i| i.dest() == v)
            else {
                break;
            };
            match i {
                Bin {
                    op: MirBinOp::BitOr | MirBinOp::Xor,
                    ty: MirTy::NicheRes,
                    lhs,
                    ..
                } => v = *lhs,
                Cast {
                    src,
                    kind: MirCastKind::Word,
                    ..
                } => v = *src,
                Cow {
                    src,
                    unique: false,
                    field: None,
                    ..
                } => v = *src,
                GcBarrier { object, .. } => v = *object,
                Alloc { .. } => {
                    // Pointer kinds alone cannot distinguish a product of
                    // vectors from one of strings. Require actual retained
                    // text lanes before selecting the text return convention.
                    if let Alloc { kind: MirAllocKind::Enum { tag: common::PRODUCT_TAG }, elems, .. } = i
                        && !elems.iter().all(|v| matches!(f.def_of(*v), Some((_, keep)) if host(keep, "string_keep")))
                    {
                        break;
                    }
                    if form == Form::Integer
                        && let Some(s) = Shape::message(i, false)
                    {
                        return Some(s.mode(form));
                    }
                    if let Some(s) = Shape::allocated(i) {
                        if form == Form::Text
                            && (s.variant
                                || matches!(
                                    i,
                                    Alloc {
                                        kind: MirAllocKind::Enum {
                                            tag: common::PRODUCT_TAG
                                        },
                                        ..
                                    }
                                ))
                            && matches!(
                                b.insts.last(),
                                Some(Cast {
                                    to: MirTy::NicheRes,
                                    kind: MirCastKind::Word,
                                    ..
                                })
                            )
                        {
                            return Some(s.mode(Form::VariantText));
                        }
                        return Some(s.mode(form));
                    } else {
                        break;
                    }
                }
                Call {
                    target, dest_hi, ..
                } if form != Form::Raw
                    && (dest_hi.is_none()
                        || matches!(
                            form,
                            Form::ScalarRecord(_) | Form::Snapshot(_) | Form::Integer
                        )) =>
                {
                    let Some(callee) = bodies.iter().find(|w| w.entry == Some(*target)) else {
                        break;
                    };
                    if let Some(s) = hint(&callee.mir, bodies, depth - 1) {
                        // A propagated failure shares only the error lane. The
                        // success product belongs to the called function.
                        if s.form == Form::VariantText && !s.variant && form == Form::Text {
                            break;
                        }
                        // The success record of a niche Result cannot
                        // describe the propagated error of a scalar Result.
                        if form == Form::Integer && matches!(s.form, Form::Text | Form::VariantText)
                        {
                            break;
                        }
                        // A wide direct return might instead be a tagged string
                        // or a scalar pair. Only follow the checked error path.
                        if dest_hi.is_some()
                            && form == Form::Integer
                            && (s.form != form
                                || !matches!(b.term,Some(Terminator::Return {hi:Some(tag),..})
                                if matches!(f.def_of(tag),Some((_,Const{c:MirConst::I64(1),..})))))
                        {
                            break;
                        }
                        // Forward an immutable success through a COW rewrap.
                        // Error text is only a candidate layout until finish
                        // checks the actual owner on each returning edge.
                        if form == Form::Text
                            && matches!(s.form, Form::Snapshot(_))
                            && matches!(b.insts.as_slice(),[
                                Cast{src,dest,to:MirTy::HeapRef,..},
                                Cow{src:a,dest:c,unique:false,field:None},
                                GcBarrier{object,dest:d,kind:MirGcKind::Safepoint},
                                Cast{src:e,to:MirTy::NicheRes,..}
                            ] if *src==v && dest==a && c==object && d==e)
                        {
                            return Some(Shape {
                                form: s.form,
                                width: 1,
                                texts: 1,
                                variant: false,
                            });
                        }
                        if matches!(s.form, Form::Snapshot(_))
                            && form == Form::Text
                            && matches!(b.insts.last(),Some(Call{dest,..}) if *dest==v)
                            && matches!(b.term,Some(Terminator::Return{lo:Some(x),..}) if x==v)
                        {
                            return Some(s);
                        }
                        return Some(s.mode(form));
                    }
                    break;
                }
                _ => break,
            }
        }
    }
    None
}

#[derive(Clone)]
struct Payload {
    shape: Shape,
    fields: Vec<ValueId>,
    slots: BTreeMap<usize, ValueId>,
    status: Option<ValueId>,
}

pub(super) struct ReturnFrame<'a> {
    pub(super) block: BlockId,
    pub(super) borrowed: &'a BTreeSet<ValueId>,
    pub(super) owned: &'a mut BTreeSet<ValueId>,
    pub(super) views: &'a mut Views,
    pub(super) constants: &'a BTreeMap<ValueId, i64>,
}

#[derive(Default)]
pub(super) struct State {
    dom: Option<Dominators>,
    pub(super) converted: BTreeSet<ValueId>,
    values: BTreeMap<ValueId, Payload>,
    remaining: BTreeMap<ValueId, usize>,
    merges: BTreeSet<ValueId>,
    // A checked failed edge is the only place the payload can be projected.
    failed: BTreeMap<ValueId, BlockId>,
    // Tag, success value and error lanes travel separately. No pointers are tagged.
    texts: BTreeMap<ValueId, (ValueId, ValueId)>,
    scalars: BTreeMap<ValueId, (ValueId, MirTy)>,
    succeeded: BTreeMap<ValueId, BlockId>,
}
impl State {
    pub(super) fn for_body(f: &MirFunc) -> Self {
        // Only a two-word call can require the integer success proof.
        let dom = f
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| {
                matches!(
                    i,
                    Call {
                        dest_hi: Some(_),
                        ..
                    }
                )
            })
            .then(|| Dominators::new(f, &f.preds()));
        Self {
            dom,
            ..Self::default()
        }
    }

    fn consume(&mut self, v: ValueId) -> Option<Payload> {
        let n = self.remaining.get_mut(&v)?;
        *n = n.checked_sub(1)?;
        self.values.get(&v).cloned()
    }
    pub(super) fn complete(&self) -> bool {
        self.converted.is_empty() && self.remaining.values().all(|&n| n == 0)
    }
    pub(super) fn contains(&self, v: &ValueId) -> bool {
        self.values.contains_key(v)
    }

    pub(super) fn construct(
        &mut self,
        i: &MirInst,
        tail: &[MirInst],
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
        uses: &[usize],
        registry: &Registry,
    ) -> Option<usize> {
        let shape = Shape::allocated(i).or_else(|| Shape::message(i, true))?;
        let Alloc {
            dest: raw,
            kind,
            elems,
            ..
        } = i
        else {
            return None;
        };
        let [
            GcBarrier {
                object,
                dest: id,
                kind: MirGcKind::Safepoint,
            },
            rest @ ..,
        ] = tail
        else {
            return None;
        };
        if object != raw || uses[raw.index()] != 1 {
            return None;
        }
        let mut fields = vec![];
        let mut used = 1;
        match kind {
            MirAllocKind::Enum {
                tag: common::PRODUCT_TAG,
            } if !shape.variant => {
                if elems.iter().any(|v| types[v.index()] != MirTy::HeapRef) {
                    return None;
                }
                fields.extend_from_slice(elems);
            }
            MirAllocKind::Enum { tag } => {
                if elems.iter().any(|v| {
                    types[v.index()]
                        != if shape.text(1) {
                            MirTy::HeapRef
                        } else {
                            MirTy::I64
                        }
                }) {
                    return None;
                }
                fields.push(constant(types, out, i64::from(*tag)));
                fields.extend(elems);
            }
            MirAllocKind::Object { type_id, .. } => {
                if registry.has_drop(*type_id) || common::is_record_type_id(*type_id) {
                    return None;
                }
                for k in 0..shape.width {
                    let mut keep = None;
                    if let Some(
                        inst @ HostInvoke {
                            dest,
                            args,
                            dest_hi: None,
                            ..
                        },
                    ) = rest.get(used - 1)
                        && host(inst, "string_keep")
                        && args.len() == 1
                        && uses[dest.index()] == 1
                        && shape.text(k)
                    {
                        keep = Some((*dest, args[0]));
                        used += 1;
                    }
                    let HeapFieldStore {
                        object,
                        index,
                        value,
                        dest,
                        owned: None,
                        ..
                    } = rest.get(used - 1)?
                    else {
                        return None;
                    };
                    if object != id || *index as usize != k || uses[dest.index()] != 0 {
                        return None;
                    }
                    let v = match keep {
                        Some((kept, src)) if kept == *value => src,
                        None => *value,
                        _ => return None,
                    };
                    if types[v.index()]
                        != if shape.text(k) {
                            MirTy::HeapRef
                        } else {
                            MirTy::I64
                        }
                    {
                        return None;
                    }
                    fields.push(v);
                    used += 1;
                }
            }
            _ => return None,
        }
        if uses[id.index()]
            != 1 + if matches!(kind, MirAllocKind::Enum { .. }) {
                0
            } else {
                shape.width
            }
        {
            return None;
        }
        self.remaining.insert(*id, 1);
        self.values.insert(
            *id,
            Payload {
                shape,
                fields,
                slots: BTreeMap::new(),
                status: None,
            },
        );
        Some(used)
    }

    pub(super) fn receive(
        &mut self,
        shape: Shape,
        call: &mut MirInst,
        types: &mut Vec<MirTy>,
        transfers: &mut Vec<MirInst>,
        views: &mut Views,
        uses: &[usize],
    ) -> Option<()> {
        let Call {
            dest,
            dest_hi,
            dest_more,
            ..
        } = call
        else {
            return None;
        };
        let id = *dest;
        let status = match shape.form {
            Form::Raw => None,
            Form::Unit => {
                types[id.index()] = MirTy::Bool;
                Some(id)
            }
            Form::Integer => Some((*dest_hi)?),
            Form::VariantText
            | Form::Rows
            | Form::Words
            | Form::Text
            | Form::ScalarRecord(_)
            | Form::Snapshot(_) => {
                types[id.index()] = MirTy::I64;
                Some(id)
            }
        };
        let fields: Vec<_> = (0..shape.width).map(|_| fresh(types)).collect();
        let mut words: Vec<_> = match shape.form {
            Form::Raw => vec![],
            Form::Unit => vec![id],
            Form::Integer => vec![id, (*dest_hi)?],
            Form::Rows | Form::Words | Form::Snapshot(_) => {
                let value = fresh(types);
                self.scalars.insert(id, (value, MirTy::HeapRef));
                vec![id, value]
            }
            Form::ScalarRecord(ty) => {
                let value = fresh(types);
                self.scalars.insert(id, (value, ty));
                vec![id, value]
            }
            Form::Text | Form::VariantText => {
                let text = fresh(types);
                let slot = views.watch_slot(types);
                transfers.push(direct(
                    fresh(types),
                    "coil_bootstrap_rf_replace",
                    &[slot, text],
                ));
                self.texts.insert(id, (text, slot));
                vec![id, text]
            }
        };
        words.extend(&fields);
        *dest = words[0];
        *dest_hi = Some(words[1]);
        *dest_more = words[2..].to_vec();
        let mut slots = BTreeMap::new();
        for (k, v) in fields.iter().enumerate() {
            if shape.text(k) {
                let slot = views.watch_slot(types);
                transfers.push(direct(
                    fresh(types),
                    "coil_bootstrap_rf_replace",
                    &[slot, *v],
                ));
                slots.insert(k, slot);
            }
        }
        self.values.insert(
            id,
            Payload {
                shape,
                fields,
                slots,
                status,
            },
        );
        if shape.form != Form::Integer {
            self.remaining.insert(id, uses[id.index()]);
        }
        Some(())
    }
    pub(super) fn niche_test(
        &mut self,
        id: ValueId,
        tail: &[MirInst],
        term: &Terminator,
        preds: &[usize],
    ) -> Option<()> {
        if tail.is_empty() && matches!(term,Terminator::Return{lo:Some(v),..} if *v==id) {
            return Some(());
        }
        let success = channel::success(tail, term, id, preds)?;
        let Terminator::Br { taken, .. } = term else {
            return None;
        };
        if *taken == success || preds[taken.index()] != 1 {
            return None;
        }
        self.consume(id)?;
        self.failed.insert(id, *taken);
        self.succeeded.insert(id, success);
        Some(())
    }
    pub(super) fn success(&mut self, id: ValueId, block: BlockId) -> Option<(ValueId, ValueId)> {
        if self.succeeded.get(&id) != Some(&block) {
            return None;
        }
        self.consume(id)?;
        self.texts.get(&id).copied()
    }
    pub(super) fn niche(&self, id: ValueId) -> bool {
        self.texts.contains_key(&id) || self.scalars.contains_key(&id)
    }
    pub(super) fn variant_result(&self, id: ValueId) -> bool {
        self.values
            .get(&id)
            .is_some_and(|p| p.shape.form == Form::VariantText)
    }
    pub(super) fn variant_success(
        &mut self,
        id: ValueId,
        dest: ValueId,
        block: BlockId,
        count: usize,
    ) -> Option<()> {
        if self.succeeded.get(&id) != Some(&block) {
            return None;
        }
        let mut p = self.consume(id)?;
        p.status = None;
        p.shape.form = Form::Raw;
        self.values.insert(dest, p);
        self.remaining.insert(dest, count);
        Some(())
    }
    pub(super) fn words(&self, id: ValueId) -> bool {
        self.values
            .get(&id)
            .is_some_and(|p| p.shape.form == Form::Words)
    }
    pub(super) fn rows(&self, id: ValueId) -> bool {
        self.values
            .get(&id)
            .is_some_and(|p| p.shape.form == Form::Rows)
    }
    pub(super) fn snapshot(&self, id: ValueId) -> Option<u32> {
        let Form::Snapshot(key) = self.values.get(&id)?.shape.form else {
            return None;
        };
        Some(key)
    }
    pub(super) fn publish(&mut self, id: ValueId, slot: ValueId) {
        self.scalars.insert(id, (slot, MirTy::HeapRef));
    }
    pub(super) fn scalar_projection(
        &mut self,
        id: ValueId,
        block: BlockId,
    ) -> Option<(ValueId, MirTy)> {
        if self.succeeded.get(&id) != Some(&block) {
            return None;
        }
        self.consume(id)?;
        self.scalars.get(&id).copied()
    }
    pub(super) fn is_scalar(&self, id: ValueId) -> bool {
        self.scalars.contains_key(&id)
    }
    pub(super) fn scalar_return(
        &mut self,
        inst: &MirInst,
        tail: &[MirInst],
        registry: &Registry,
        uses: &[usize],
        types: &[MirTy],
        block: BlockId,
    ) -> Option<MirTy> {
        let Alloc {
            dest: raw,
            kind:
                MirAllocKind::Object {
                    nfields: 1,
                    type_id,
                },
            elems,
            kinds,
        } = inst
        else {
            return None;
        };
        let [
            GcBarrier {
                object,
                dest: id,
                kind: MirGcKind::Safepoint,
            },
            HeapFieldStore {
                object: record,
                value,
                index: 0,
                scalar: true,
                owned: None,
                dest,
            },
            Cast {
                src,
                kind: MirCastKind::Word,
                to: MirTy::NicheRes,
                dest: result,
            },
        ] = tail
        else {
            return None;
        };
        let ty = match types[value.index()] {
            MirTy::MaybeObj => {
                self.integer_use(*value, block)?;
                MirTy::I64
            }
            MirTy::I64 if self.integer(*value) => {
                self.integer_use(*value, block)?;
                MirTy::I64
            }
            ty => ty,
        };
        if registry.has_drop(*type_id)
            || common::is_record_type_id(*type_id)
            || !elems.is_empty()
            || *kinds != common::pack_word_kinds([common::WORD_SCALAR])
            || object != raw
            || id != record
            || id != src
            || uses[raw.index()] != 1
            || uses[id.index()] != 2
            || uses[dest.index()] != 0
            || uses[result.index()] != 1
            || !matches!(ty, MirTy::I64 | MirTy::Bool)
        {
            return None;
        }
        self.scalars.insert(*result, (*value, ty));
        Some(ty)
    }
    // A two-word Result carries the integer on success and a pointer
    // on failure. Require a test of this exact returned tag before
    // exposing either representation. Other consumers fail closed.
    pub(super) fn integer_test(
        &mut self,
        id: ValueId,
        tail: &[MirInst],
        term: &Terminator,
        preds: &[usize],
        uses: &[usize],
        returns: &BTreeMap<BlockId, ValueId>,
    ) -> Option<()> {
        // Both lanes may pass through together without observing either.
        // finish checks the complete shape before moving the watched fields.
        if tail.is_empty()
            && let Terminator::Return {
                lo: Some(v),
                hi: Some(h),
                more,
            } = term
            && *v == id
            && self.values.get(&id)?.status == Some(*h)
            && more.is_empty()
            && uses[id.index()] == 1
            && uses[h.index()] == 1
        {
            self.remaining.insert(id, 1);
            return Some(());
        }
        let [
            Const {
                dest: z,
                c: MirConst::I64(tag @ (0 | 1)),
            },
            Cmp {
                dest: test,
                op: MirCmpOp::Eq,
                ty: MirTy::I64,
                lhs,
                rhs,
            },
        ] = tail
        else {
            return None;
        };
        let Terminator::Br {
            cond,
            taken,
            not_taken,
        } = term
        else {
            return None;
        };
        let (taken, not_taken) = if *tag == 1 {
            (not_taken, taken)
        } else {
            (taken, not_taken)
        };
        if Some(*lhs) != self.values.get(&id)?.status
            || z != rhs
            || test != cond
            || taken == not_taken
            || uses[lhs.index()] != 1
            || preds[taken.index()] != 1
            || preds[not_taken.index()] != 1
        {
            return None;
        }
        let direct = usize::from(returns.get(taken) == Some(&id));
        self.remaining
            .insert(id, uses[id.index()].checked_sub(direct)?);
        self.succeeded.insert(id, *taken);
        self.failed.insert(id, *not_taken);
        Some(())
    }
    pub(super) fn integer(&self, id: ValueId) -> bool {
        self.values
            .get(&id)
            .is_some_and(|p| p.shape.form == Form::Integer)
    }
    pub(super) fn integer_use(&mut self, id: ValueId, block: BlockId) -> Option<()> {
        // integer_test verified the success successor has just one
        // predecessor. It must dominate the use (for a phi, its source
        // edge). The low word is never available on the failed edge.
        if !self
            .dom
            .as_ref()?
            .dominates(*self.succeeded.get(&id)?, block)
            || self.consume(id)?.shape.form != Form::Integer
        {
            return None;
        }
        Some(())
    }
    pub(super) fn test(
        &mut self,
        id: ValueId,
        test: ValueId,
        term: &Terminator,
        preds: &[usize],
    ) -> Option<()> {
        let Terminator::Br {
            cond,
            not_taken,
            taken,
        } = term
        else {
            return None;
        };
        if *cond != test || not_taken == taken || preds[not_taken.index()] != 1 {
            return None;
        }
        if self.values.get(&id)?.shape.form != Form::Unit {
            return None;
        }
        self.consume(id)?;
        self.failed.insert(id, *not_taken);
        Some(())
    }
    // Project only the failure payload. The original success type may
    // differ from the caller's, but every error field must still match.
    fn failure(&mut self, src: ValueId, block: BlockId) -> Option<Payload> {
        let mut p = self.consume(src)?;
        if p.status.is_some() && self.failed.get(&src) != Some(&block) {
            return None;
        }
        p.status = None;
        p.shape.form = Form::Raw;
        Some(p)
    }
    pub(super) fn alias(
        &mut self,
        src: ValueId,
        dest: ValueId,
        block: BlockId,
        uses: &[usize],
    ) -> Option<()> {
        let p = self.failure(src, block)?;
        self.values.insert(dest, p);
        self.remaining.insert(dest, uses[dest.index()]);
        Some(())
    }
    pub(super) fn variant(&self, id: ValueId) -> bool {
        self.values
            .get(&id)
            .is_some_and(|p| p.status.is_none() && p.shape.variant)
    }
    pub(super) fn variant_words(&mut self, id: ValueId) -> Option<Vec<ValueId>> {
        if !self.variant(id) {
            return None;
        }
        Some(self.consume(id)?.fields)
    }
    // Never let a raw enum pointer escape into native phis. Reserve the
    // scalar destinations now so uses in the loop body can be checked.
    // Backedge operands are resolved after every producer is known.
    pub(super) fn reserve_merge(
        &mut self,
        dest: ValueId,
        args: &[(BlockId, ValueId)],
        uses: usize,
        types: &mut Vec<MirTy>,
    ) -> Option<()> {
        let shape = args.iter().find_map(|(_, v)| self.inline_shape(*v))?;
        if !shape.variant || shape.texts != 0 {
            return None;
        }
        let fields = (0..shape.width).map(|_| fresh(types)).collect();
        self.values.insert(
            dest,
            Payload {
                shape,
                fields,
                slots: BTreeMap::new(),
                status: None,
            },
        );
        self.remaining.insert(dest, uses);
        self.merges.insert(dest);
        Some(())
    }

    pub(super) fn finish_merges(&mut self, f: &mut MirFunc) -> Option<()> {
        if self.merges.is_empty() {
            return Some(());
        }
        for block in &mut f.blocks {
            let out = &mut block.insts;
            for inst in std::mem::take(out) {
                let Phi { dest, args, .. } = &inst else {
                    out.push(inst);
                    continue;
                };
                if !self.merges.remove(dest) {
                    out.push(inst);
                    continue;
                }
                let target = self.values.get(dest)?.clone();
                let mut lanes = vec![Vec::new(); target.fields.len()];
                for &(pred, id) in args {
                    if self.inline_shape(id)? != target.shape {
                        return None;
                    }
                    let words = self.variant_words(id)?;
                    if words.len() != lanes.len() {
                        return None;
                    }
                    for (lane, word) in lanes.iter_mut().zip(words) {
                        if f.types[word.index()] != MirTy::I64 {
                            return None;
                        }
                        lane.push((pred, word));
                    }
                }
                for (dest, args) in target.fields.into_iter().zip(lanes) {
                    out.push(Phi {
                        dest,
                        args,
                        ty: MirTy::I64,
                    });
                }
            }
        }
        self.merges.is_empty().then_some(())
    }
    pub(super) fn inline_shape(&self, id: ValueId) -> Option<Shape> {
        let p = self.values.get(&id)?;
        (p.status.is_none() && p.shape.form == Form::Raw).then_some(p.shape)
    }
    pub(super) fn inline_fields(&mut self, id: ValueId) -> Option<Vec<ValueId>> {
        self.inline_shape(id)?;
        Some(self.consume(id)?.fields)
    }
    pub(super) fn inline_input(
        &mut self,
        id: ValueId,
        f: &mut MirFunc,
        count: usize,
        shape: Shape,
    ) {
        f.types[id.index()] = MirTy::I64;
        let mut fields = vec![id];
        fields.extend((1..shape.width).map(|_| fresh(&mut f.types)));
        f.params.extend_from_slice(&fields[1..]);
        self.values.insert(
            id,
            Payload {
                shape,
                fields,
                slots: BTreeMap::new(),
                status: None,
            },
        );
        self.remaining.insert(id, count);
    }
    // Leave the text in its watched slot while the caller inspects it.
    pub(super) fn borrow_error(&mut self, id: ValueId, block: BlockId) -> Option<ValueId> {
        if !self.variant_result(id) || self.failed.get(&id) != Some(&block) {
            return None;
        }
        self.consume(id)?;
        Some(self.texts.get(&id)?.0)
    }
    pub(super) fn error_slot(&mut self, id: ValueId, block: BlockId) -> Option<ValueId> {
        // Only a proven failure edge owns this slot. An enum stores its
        // error in the dedicated text lane, a snapshot in field zero.
        if self.failed.get(&id) != Some(&block) {
            return None;
        }
        if self.variant_result(id) {
            self.consume(id)?;
            return Some(self.texts.get(&id)?.1);
        }
        if !self.mapped_error(id) {
            return None;
        }
        self.failure(id, block)?.slots.get(&0).copied()
    }
    pub(super) fn mapped_error(&self, id: ValueId) -> bool {
        self.values.get(&id).is_some_and(|p| p.shape.mapped())
    }
    pub(super) fn match_fields(
        &mut self,
        body: &[MirInst],
        term: &mut Terminator,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
        texts: &mut Vec<ValueId>,
    ) -> Option<()> {
        let Terminator::JumpIfMatch {
            scrutinee,
            tag,
            payloads,
            taken,
            not_taken,
        } = term
        else {
            return None;
        };
        let p = self.consume(*scrutinee)?;
        if !p.shape.variant
            || p.status.is_some()
            || payloads.len() + 1 != p.shape.width
            || body.len() != payloads.len()
        {
            return None;
        }
        for (j, (i, &v)) in body.iter().zip(payloads.iter()).enumerate() {
            if !matches!(i,MatchPayload{dest,scrutinee:s,index} if *dest==v && s==scrutinee && *index as usize==j)
                || types[v.index()]
                    != if p.shape.text(j + 1) {
                        MirTy::HeapRef
                    } else {
                        MirTy::I64
                    }
            {
                return None;
            }
            if p.shape.text(j + 1) {
                p.slots.get(&(j + 1))?;
                texts.push(v);
            }
            self.consume(*scrutinee)?;
            out.push(cleanup::copy(v, p.fields[j + 1]));
        }
        let expected = constant(types, out, i64::from(*tag));
        let cond = fresh(types);
        types[cond.index()] = MirTy::Bool;
        out.push(Cmp {
            dest: cond,
            op: MirCmpOp::Eq,
            ty: MirTy::I64,
            lhs: p.fields[0],
            rhs: expected,
        });
        *term = Terminator::Br {
            cond,
            taken: *taken,
            not_taken: *not_taken,
        };
        Some(())
    }
    pub(super) fn project(
        &mut self,
        id: ValueId,
        slot: usize,
        ty: MirTy,
    ) -> Option<(ValueId, bool)> {
        let p = self.consume(id)?;
        if p.status.is_some() || p.shape.variant {
            return None;
        }
        let v = *p.fields.get(slot)?;
        let text = p.shape.text(slot);
        if ty != if text { MirTy::HeapRef } else { MirTy::I64 } {
            return None;
        }
        Some((v, text))
    }
    pub(super) fn finish(
        &mut self,
        shape: Shape,
        term: &mut Terminator,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
        frame: ReturnFrame<'_>,
    ) -> Option<()> {
        let ReturnFrame {
            block,
            borrowed,
            owned,
            views,
            constants,
        } = frame;
        let Terminator::Return {
            lo: Some(v),
            hi,
            more,
        } = term
        else {
            return None;
        };
        let mut words = vec![];
        let mut payload = None;
        match shape.form {
            // Private result lanes are status, owned error (zero on
            // success), then the success payload fields.
            Form::VariantText => {
                let pos = out.iter().rposition(|i| !matches!(i, KeepAlive { .. }))?;
                if out[pos + 1..].iter().any(|i| i.operands().contains(v)) {
                    return None;
                }
                match out.remove(pos) {
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::NicheRes,
                    } if dest == *v => {
                        payload = Some(self.consume(src)?);
                        words.push(constant(types, out, 0));
                        words.push(constant(types, out, 0));
                    }
                    Bin {
                        dest,
                        lhs,
                        rhs,
                        op: MirBinOp::BitOr,
                        ty: MirTy::NicheRes,
                    } if dest == *v
                        && constants.get(&rhs) == Some(&1)
                        && (borrowed.contains(&lhs) || owned.contains(&lhs)) =>
                    {
                        let copy = if owned.remove(&lhs) {
                            lhs
                        } else {
                            let copy = fresh(types);
                            clone_text(types, out, lhs, copy);
                            copy
                        };
                        if !owned.is_empty() {
                            return None;
                        }
                        words.extend([rhs, copy]);
                    }
                    _ => return None,
                }
            }
            Form::Raw => payload = Some(self.consume(*v)?),
            Form::Unit => {
                if let Some(p) = self.values.get(v) {
                    let status = p.status?;
                    words.push(status);
                    payload = Some(self.consume(*v)?);
                } else {
                    // Keep unrelated owners live across the return cast.
                    // The niche is private and must not itself be retained.
                    let pos = out.iter().rposition(|i| !matches!(i, KeepAlive { .. }))?;
                    if out[pos + 1..].iter().any(|i| i.operands().contains(v)) {
                        return None;
                    }
                    let Cast {
                        dest,
                        src,
                        to: MirTy::NicheOpt,
                        kind: MirCastKind::Word,
                    } = out.remove(pos)
                    else {
                        return None;
                    };
                    if dest != *v {
                        return None;
                    }
                    if constants.get(&src) != Some(&0) {
                        payload = Some(self.consume(src)?);
                    }
                    let flag = fresh(types);
                    types[flag.index()] = MirTy::Bool;
                    out.push(Const {
                        dest: flag,
                        c: MirConst::Bool(payload.is_some()),
                    });
                    words.push(flag);
                }
            }
            Form::Rows | Form::Words | Form::Text | Form::ScalarRecord(_) | Form::Snapshot(_) => {
                if let Some(&(value, ty)) = self.scalars.get(v) {
                    if shape.form != Form::ScalarRecord(ty)
                        && !(matches!(shape.form, Form::Rows | Form::Words | Form::Snapshot(_))
                            && ty == MirTy::HeapRef)
                    {
                        return None;
                    }
                    if self.values.contains_key(v) {
                        let p = self.consume(*v)?;
                        if p.shape != shape {
                            return None;
                        }
                        words.extend([*v, value]);
                        payload = Some(p);
                    } else {
                        words.push(constant(types, out, 0));
                        if ty == MirTy::Bool {
                            let word = fresh(types);
                            out.push(Cast {
                                src: value,
                                dest: word,
                                kind: MirCastKind::Word,
                                to: MirTy::I64,
                            });
                            words.push(word);
                        } else {
                            words.push(value);
                        }
                    }
                } else if self.converted.remove(v) {
                    if !out.is_empty() || !owned.is_empty() {
                        return None;
                    }
                    words.push(constant(types, out, 0));
                    words.push(*v);
                } else if let Some(&(_, slot)) = self.texts.get(v) {
                    let p = self.consume(*v)?;
                    if p.shape != shape || !owned.is_empty() {
                        return None;
                    }
                    let moved = fresh(types);
                    out.push(direct(moved, "coil_bootstrap_rf_move_text", &[slot]));
                    words.extend([*v, moved]);
                    payload = Some(p);
                } else {
                    let inst = out.pop()?;
                    match inst {
                        Bin {
                            dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::NicheRes,
                            lhs,
                            rhs,
                        } if dest == *v && constants.get(&rhs) == Some(&1) => {
                            payload = Some(if shape.mapped() && !self.contains(&lhs) {
                                if types[lhs.index()] != MirTy::HeapRef
                                    || !(owned.contains(&lhs) || borrowed.contains(&lhs))
                                {
                                    return None;
                                }
                                Payload {
                                    shape: shape.mode(Form::Raw),
                                    fields: vec![lhs],
                                    slots: BTreeMap::new(),
                                    status: None,
                                }
                            } else {
                                self.consume(lhs)?
                            });
                            words.push(rhs);
                            words.push(constant(types, out, 0));
                        }
                        Cast {
                            dest,
                            kind: MirCastKind::Word,
                            to: MirTy::NicheRes,
                            src,
                        } if dest == *v && shape.form == Form::Text => {
                            words.push(constant(types, out, 0));
                            if owned.remove(&src) && owned.is_empty() {
                                words.push(src);
                            } else if borrowed.contains(&src) && owned.is_empty() {
                                let copy = fresh(types);
                                clone_text(types, out, src, copy);
                                words.push(copy);
                            } else {
                                return None;
                            }
                        }
                        _ => return None,
                    }
                }
            }
            Form::Integer if self.integer(*v) && self.values.get(v)?.status == *hi => {
                let p = self.consume(*v)?;
                words.extend([*v, p.status?]);
                payload = Some(p);
            }
            Form::Integer => {
                let tag = (*hi)?;
                match *constants.get(&tag)? {
                    0 if types[v.index()] == MirTy::I64 => words.push(*v),
                    1 if self.integer(*v) && self.failed.get(v) == Some(&block) => {
                        // Optimized propagation can reuse the low lane instead
                        // of casting back from the proven error projection.
                        payload = Some(self.consume(*v)?);
                        words.push(constant(types, out, 0));
                    }
                    1 => {
                        let pos = out.iter().rposition(|i| i.dest() == *v)?;
                        let Cast {
                            src,
                            to: MirTy::I64,
                            kind: MirCastKind::Word,
                            ..
                        } = out.remove(pos)
                        else {
                            return None;
                        };
                        payload = Some(self.failure(src, block)?);
                        words.push(constant(types, out, 0));
                    }
                    _ => return None,
                }
                words.push(tag);
            }
        }
        if let Some(p) = payload {
            if p.shape.mode(shape.form) != shape || (p.status.is_some() && p.shape != shape) {
                return None;
            }
            if shape.variant && shape.text(1) && p.fields.len() == 1 {
                if !owned.is_empty() {
                    return None;
                }
                words.extend([p.fields[0], constant(types, out, 0)]);
                *v = words[0];
                *hi = Some(words[1]);
                *more = words[2..].to_vec();
                return Some(());
            }
            // Stage all owned inputs before the first fallible copy. Do not
            // move any watched owner out until every lane is initialized.
            let mut slots = p.slots;
            for (k, &field) in p.fields.iter().enumerate() {
                if !shape.text(k) || slots.contains_key(&k) {
                    continue;
                }
                if owned.remove(&field) {
                    let slot = views.watch_slot(types);
                    out.push(direct(
                        fresh(types),
                        "coil_bootstrap_rf_replace",
                        &[slot, field],
                    ));
                    slots.insert(k, slot);
                } else if !borrowed.contains(&field) {
                    return None;
                }
            }
            if !owned.is_empty() {
                return None;
            }
            for (k, &field) in p.fields.iter().enumerate() {
                if shape.text(k) && !slots.contains_key(&k) {
                    let slot = views.watch_slot(types);
                    let copy = fresh(types);
                    clone_text(types, out, field, copy);
                    out.push(direct(
                        fresh(types),
                        "coil_bootstrap_rf_replace",
                        &[slot, copy],
                    ));
                    slots.insert(k, slot);
                }
            }
            for (k, field) in p.fields.into_iter().enumerate() {
                if let Some(slot) = slots.get(&k) {
                    let moved = fresh(types);
                    out.push(direct(moved, "coil_bootstrap_rf_move_text", &[*slot]));
                    words.push(moved);
                } else {
                    words.push(field);
                }
            }
        } else {
            let z = constant(types, out, 0);
            words.extend(vec![z; shape.width]);
        }
        *v = words[0];
        *hi = Some(words[1]);
        *more = words[2..].to_vec();
        Some(())
    }
}
impl Shape {
    pub(super) fn signature(self, f: &mut MirFunc) {
        let mut types = vec![MirTy::I64; self.offset() + self.width];
        if self.form == Form::Unit {
            types[0] = MirTy::Bool;
        }
        f.set_wide_result(&types);
    }
    pub(super) fn matching(self, i: &MirInst) -> bool {
        Self::allocated(i)
            .or_else(|| Self::message(i, true))
            .is_some_and(|s| s.mode(self.form) == self)
    }
}

// A shape hint only. The caller verifies that each published row owns
// its backing and that no borrowed elements escape the callee.
pub(super) fn returns_rows(f: &MirFunc, bodies: &[NativeBody]) -> bool {
    let from_push = |body: &MirFunc, v| {
        matches!(body.def_of(v),Some((_,Phi{args,..}))
        if args.iter().any(|(_,v)| matches!(body.def_of(*v),Some((_,GcBarrier{object,..}))
            if matches!(body.def_of(*object),Some((_,ArrayPush{..}))))))
    };
    f.blocks.iter().any(|b| {
        let Some(Cast{dest,src,to:MirTy::NicheRes,kind:MirCastKind::Word})=b.insts.last()
            else {return false};
        if !returns(b,*dest){return false;}
        if from_push(f,*src){return true;}
        let Some((_,Call{target,..}))=f.def_of(*src) else{return false};
        bodies.iter().find(|w|w.entry==Some(*target)).is_some_and(|w|
            w.mir.blocks.iter().any(|b|matches!(b.term,Some(Terminator::Return{lo:Some(v),..}) if from_push(&w.mir,v))))
    })
}

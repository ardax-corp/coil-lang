//! Materialize a complete factory return at a single synchronous C borrow.
//! Keep pointer lanes as SSA values until Cranelift addresses the word image.
use super::*;
use common::tag;

enum Lane {
    ZeroAggregate,
    Number(ValueId),
    Text(ValueId),
    Empty,
    Child(Image),
    Names(ValueId),
}
struct Image(Vec<Lane>);

#[derive(Default)]
pub(super) struct Loans {
    records: BTreeMap<ValueId, Image>,
    children: BTreeMap<ValueId, Image>,
}

impl Loans {
    pub(super) fn contains(&self, v: &ValueId) -> bool {
        self.records.contains_key(v)
    }
    pub(super) fn pending(&self) -> bool {
        !self.records.is_empty() || !self.children.is_empty()
    }

    // Only private, single-block records. No aliases, calls through unknown
    // code, or mutation of borrowed buffers between a store and the call.
    pub(super) fn factory(
        rest: &[MirInst],
        id: ValueId,
        uses: usize,
        copies: impl Fn(Label) -> bool,
    ) -> bool {
        let mut left = uses;
        for (k, i) in rest.iter().enumerate() {
            if !i.operands().contains(&id) {
                continue;
            }
            if matches!(i,HeapFieldStore{object,value,..} if *object==id && *value!=id) {
                left = left.saturating_sub(1);
            } else {
                if let Call { target, args, .. } = i {
                    // Reassignment can leave one dead clear of the old
                    // scalar image after the synchronous copy.
                    let cleared = left == 2
                        && rest[k + 1..]
                            .iter()
                            .any(|j| matches!(j,ClearWord{value,..} if *value==id));
                    return (left == 1 || cleared)
                        && matches!(args.as_slice(),[owner,v] if *v==id && *owner!=id)
                        && copies(*target);
                }
                return left == 1
                    && matches!(i,Alloc{kind:MirAllocKind::Array,elems,..} if *elems==[id])
                    || left == 1
                        && matches!(i,ExternCall{sig,args,..} if sig.params.iter().zip(args.iter().skip(3)).any(|(t,v)|*v==id && common::decode_tag_operand(*t).0==tag::STRUCT_REF));
            }
        }
        false
    }

    pub(super) fn start(
        &mut self,
        pool: &mut Pool<'_>,
        dest: ValueId,
        fields: Vec<managed::Field>,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
    ) -> Option<()> {
        let mut image = vec![];
        for field in fields {
            image.push(match field {
                managed::Field::Literal(idx) => {
                    let v = fresh(types);
                    pool.literal(types, out, v, idx)?;
                    Lane::Text(v)
                }
                managed::Field::Scalar(n) => Lane::Number(constant(types, out, n)),
                managed::Field::Vacant => Lane::Empty,
                _ => return None,
            });
        }
        self.records.insert(dest, Image(image));
        Some(())
    }
    pub(super) fn initialized(
        &mut self,
        v: ValueId,
        header: Vec<Option<i64>>,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
    ) {
        let lanes = header
            .into_iter()
            .map(|n| match n {
                Some(n) => Lane::Number(constant(types, out, n)),
                None => Lane::ZeroAggregate,
            })
            .collect();
        self.records.insert(v, Image(lanes));
    }
    pub(super) fn child(&mut self, src: ValueId, dest: ValueId) -> Option<()> {
        self.children.insert(dest, self.records.remove(&src)?);
        Some(())
    }
    pub(super) fn store(
        &mut self,
        object: ValueId,
        index: usize,
        value: ValueId,
        scalar: bool,
        strings: bool,
        rows: bool,
    ) -> Option<()> {
        let lane = self.records.get_mut(&object)?.0.get_mut(index)?;
        *lane = match (&*lane, scalar) {
            (Lane::Number(_), true) => Lane::Number(value),
            (Lane::Text(_), false) if strings => Lane::Text(value),
            (Lane::Empty, false) if rows => Lane::Names(value),
            (Lane::Empty, false) => Lane::Child(self.children.remove(&value)?),
            _ => return None,
        };
        Some(())
    }
    pub(super) fn pack(
        &mut self,
        object: ValueId,
        layouts: &[common::CStructLayout],
        native: &MirCStruct,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
    ) -> Option<()> {
        let id = native.id;
        let layout = layouts.get(id as usize)?;
        if layout.size != native.size
            || layout.align != native.align
            || common::flat_c_struct_fields(layouts, id)? != native.fields
        {
            return None;
        }
        self.records
            .remove(&object)?
            .emit(object, layouts, id, types, out)
    }
}

impl Image {
    fn emit(
        self,
        dest: ValueId,
        layouts: &[common::CStructLayout],
        id: u32,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
    ) -> Option<()> {
        let layout = layouts.get(id as usize)?;
        if !(1..=256).contains(&layout.size)
            || layout.align > 8
            || layout.fields.len() != self.0.len()
            || layout.offsets.len() != self.0.len()
        {
            return None;
        }
        let zero = constant(types, out, 0);
        let mut words = vec![zero; layout.size.div_ceil(8) as usize];
        let mut slots: Vec<_> = layout.fields.iter().zip(&layout.offsets).collect();
        slots.sort_by_key(|((name, _), _)| name);
        for (((_, code), &offset), lane) in slots.into_iter().zip(self.0) {
            let (t, aux) = common::decode_tag_operand(*code);
            let word = words.get_mut((offset / 8) as usize)?;
            let value = match (t, lane) {
                (tag::INT32 | tag::UINT32, Lane::Number(v))
                    if offset % 4 == 0 && offset + 4 <= layout.size =>
                {
                    let mask = constant(types, out, u32::MAX as i64);
                    let bits = fresh(types);
                    out.push(Bin {
                        dest: bits,
                        op: MirBinOp::BitAnd,
                        ty: MirTy::I64,
                        lhs: v,
                        rhs: mask,
                    });
                    let rhs = if offset % 8 == 4 {
                        let shift = constant(types, out, 32);
                        let high = fresh(types);
                        out.push(Bin {
                            dest: high,
                            op: MirBinOp::Shl,
                            ty: MirTy::I64,
                            lhs: bits,
                            rhs: shift,
                        });
                        high
                    } else {
                        bits
                    };
                    let joined = fresh(types);
                    out.push(Bin {
                        dest: joined,
                        op: MirBinOp::BitOr,
                        ty: MirTy::I64,
                        lhs: *word,
                        rhs,
                    });
                    *word = joined;
                    continue;
                }
                (tag::STRUCT | tag::ARRAY, Lane::ZeroAggregate) => continue,
                (tag::INT | tag::UINT64, Lane::Number(v)) => v,
                (tag::STRING, Lane::Text(v)) => v,
                (tag::CONST_STRUCTS | tag::STRINGS, Lane::Empty) => zero,
                (tag::CONST_STRUCTS, Lane::Child(child)) => {
                    let nested = fresh(types);
                    child.emit(nested, layouts, aux, types, out)?;
                    nested
                }
                (tag::STRINGS, Lane::Names(view)) => {
                    let ptr = fresh(types);
                    out.push(direct(ptr, "rf_string_items", &[view]));
                    ptr
                }
                _ => return None,
            };
            if offset % 8 != 0 || offset + 8 > layout.size {
                return None;
            }
            *word = value;
        }
        out.push(direct(dest, "rf_record", &words));
        Some(())
    }
}

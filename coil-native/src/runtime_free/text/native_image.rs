//! Caller storage for pointer-free records initialized by a synchronous
//! native out parameter. A new call can overwrite its stack slot. Only
//! field projections may consume the returned address, never a phi or exit.
use super::*;
use common::tag;

pub(super) fn output(
    f: &MirFunc,
    bodies: &[NativeBody],
    layouts: &[common::CStructLayout],
) -> Option<(ValueId, u32)> {
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let [
        Call {
            dest,
            target,
            args,
            dest_hi: None,
            dest_more,
        },
        LoadStatic { .. },
        LoadStatic { .. },
        LoadStatic { .. },
        ExternCall {
            sig, args: inputs, ..
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    if !args.is_empty()
        || !dest_more.is_empty()
        || !returns(b, *dest)
        || f.ret_ty != Some(MirTy::HeapRef)
        || sig.ret != tag::VOID
        || inputs.iter().filter(|v| *v == dest).count() != 1
    {
        return None;
    }
    let k = inputs.get(3..)?.iter().position(|v| v == dest)?;
    let (tag::STRUCT_MUT, id) = common::decode_tag_operand(*sig.params.get(k)?) else {
        return None;
    };
    let layout = layouts.get(id as usize)?;
    let native = sig.struct_layout(id)?;
    if !(1..=4096).contains(&layout.size)
        || layout.align > 8
        || layout.size != native.size
        || layout.align != native.align
        || common::flat_c_struct_fields(layouts, id)? != native.fields
    {
        return None;
    }
    let ctor = &bodies.iter().find(|w| w.entry == Some(*target))?.mir;
    factory(ctor, layouts, id, false)?;
    Some((*dest, id))
}

fn fields(layout: &common::CStructLayout) -> Vec<(u32, u32)> {
    let mut slots: Vec<_> = layout.fields.iter().zip(&layout.offsets).collect();
    slots.sort_by_key(|((name, _), _)| name);
    slots
        .into_iter()
        .map(|((_, code), offset)| (*code, *offset))
        .collect()
}

// Prove all initialization, including the fixed arrays, before replacing
// the allocations with zero words. Never elide a user constructor or drop.
pub(super) fn factory(
    f: &MirFunc,
    layouts: &[common::CStructLayout],
    id: u32,
    initial: bool,
) -> Option<Vec<Option<i64>>> {
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let Some(Terminator::Return {
        lo: Some(root),
        hi: None,
        more,
    }) = &b.term
    else {
        return None;
    };
    if !f.params.is_empty() || f.cleanup.is_some() || !more.is_empty() {
        return None;
    }
    let mut members = BTreeMap::<ValueId, Vec<(ValueId, bool)>>::new();
    let mut arrays = BTreeMap::new();
    let mut zeros = BTreeSet::new();
    let mut literals = BTreeMap::new();
    let mut header = vec![];
    let mut body = b.insts.as_slice();
    while let [i, rest @ ..] = body {
        if initial
            && let Const {
                dest,
                c: MirConst::I64(n),
            } = i
        {
            literals.insert(*dest, *n);
            if *n == 0 {
                zeros.insert(*dest);
            }
            body = rest;
            continue;
        }
        if let Const {
            dest,
            c: MirConst::I64(0) | MirConst::F64(0) | MirConst::Bool(false),
        } = i
        {
            zeros.insert(*dest);
            body = rest;
            continue;
        }
        let Alloc {
            dest, kind, elems, ..
        } = i
        else {
            return None;
        };
        let [
            GcBarrier {
                object,
                dest: v,
                kind: MirGcKind::Safepoint,
            },
            tail @ ..,
        ] = rest
        else {
            return None;
        };
        if object != dest {
            return None;
        }
        body = tail;
        match kind {
            MirAllocKind::Array if elems.iter().all(|e| zeros.contains(e)) => {
                arrays.insert(*v, elems.len());
            }
            MirAllocKind::Object { type_id, nfields }
                if common::is_record_type_id(*type_id) && elems.is_empty() =>
            {
                let mut data = vec![];
                for slot in 0..*nfields {
                    let [
                        HeapFieldStore {
                            index,
                            value,
                            object,
                            scalar,
                            owned: None,
                            ..
                        },
                        next @ ..,
                    ] = body
                    else {
                        return None;
                    };
                    if *object != *v || *index as usize != slot as usize {
                        return None;
                    }
                    data.push((*value, *scalar));
                    body = next;
                }
                members.insert(*v, data);
            }
            _ => return None,
        }
    }
    let mut todo = vec![(*root, id)];
    while let Some((v, id)) = todo.pop() {
        let slots = fields(layouts.get(id as usize)?);
        let data = members.remove(&v)?;
        if slots.len() != data.len() {
            return None;
        }
        for ((value, scalar), (code, _)) in data.into_iter().zip(slots) {
            // Only the outer integer fields can have nonzero initializers.
            // Embedded arrays and structures are recursively proven zero.
            if initial && v == *root {
                if scalar {
                    header.push(Some(*literals.get(&value)?));
                    continue;
                }
                header.push(None);
            }
            match common::decode_tag_operand(code) {
                (tag::STRUCT, child) if !scalar => todo.push((value, child)),
                (tag::ARRAY, aux) if !scalar => {
                    let (elem, n) = common::decode_array_aux(aux);
                    if !common::is_c_array_elem(elem) || arrays.remove(&value)? != n as usize {
                        return None;
                    }
                }
                (kind, 0) if scalar && common::is_c_array_elem(kind) && zeros.contains(&value) => {}
                _ => return None,
            }
        }
    }
    (members.is_empty() && arrays.is_empty()).then_some(header)
}

#[derive(Default)]
pub(super) struct Projections(BTreeMap<ValueId, (u32, usize)>);
impl Projections {
    pub fn register(&mut self, v: ValueId, id: u32, uses: usize) {
        self.0.insert(v, (id, uses));
    }
    pub fn has(&self, v: &ValueId) -> bool {
        self.0.contains_key(v)
    }
    pub fn complete(&self) -> bool {
        self.0.values().all(|(_, left)| *left == 0)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn load(
        &mut self,
        layouts: &[common::CStructLayout],
        object: ValueId,
        slot: usize,
        dest: ValueId,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
        uses: usize,
        views: &mut Views,
        scalars: &mut BTreeSet<ValueId>,
    ) -> Option<()> {
        let (id, left) = self.0.get_mut(&object)?;
        *left = left.checked_sub(1)?;
        let (code, offset) = *fields(layouts.get(*id as usize)?).get(slot)?;
        let offset = constant(types, out, offset.into());
        let ptr = fresh(types);
        out.push(Bin {
            dest: ptr,
            op: MirBinOp::Add,
            ty: MirTy::I64,
            lhs: object,
            rhs: offset,
        });
        match (common::decode_tag_operand(code), types[dest.index()]) {
            ((tag::STRUCT, id), MirTy::HeapRef) => {
                self.register(dest, id, uses);
                out.push(cleanup::copy(dest, ptr));
            }
            ((tag::ARRAY, aux), MirTy::HeapRef) => {
                let (tag::UINT8, count) = common::decode_array_aux(aux) else {
                    return None;
                };
                let n = constant(types, out, count.into());
                let view = views.slot(types);
                out.push(direct(
                    dest,
                    "coil_bootstrap_rf_expand_bytes",
                    &[view, ptr, n],
                ));
                scalars.insert(dest);
            }
            ((tag::FLOAT32, 0), MirTy::F64) => out.push(direct(dest, "rf_load_float32", &[ptr])),
            ((kind, 0), MirTy::I64) => {
                let size = if kind == tag::INT {
                    8
                } else {
                    common::sized_int_bytes(kind)?
                };
                let zero = constant(types, out, 0);
                let width = constant(types, out, size as i64);
                if matches!(kind, tag::INT8 | tag::INT16 | tag::INT32) {
                    let raw = fresh(types);
                    out.push(direct(raw, "rf_out_read", &[ptr, zero, width]));
                    let sign = constant(types, out, 1 << (8 * size - 1));
                    let biased = fresh(types);
                    out.push(Bin {
                        dest: biased,
                        op: MirBinOp::Xor,
                        ty: MirTy::I64,
                        lhs: raw,
                        rhs: sign,
                    });
                    out.push(Bin {
                        dest,
                        op: MirBinOp::Sub,
                        ty: MirTy::I64,
                        lhs: biased,
                        rhs: sign,
                    });
                } else {
                    out.push(direct(dest, "rf_out_read", &[ptr, zero, width]));
                }
            }
            _ => return None,
        }
        Some(())
    }
}

// Consume the initializer only for one direct synchronous mutation.
// Count the remaining projections, including those in successor blocks.
pub(super) fn mutation(rest: &[MirInst], v: ValueId, uses: usize) -> Option<(u32, usize)> {
    let mut left = uses;
    for i in rest {
        if !i.operands().contains(&v) {
            continue;
        }
        left = left.checked_sub(1)?;
        match i {
            HeapFieldStore {
                object,
                value,
                scalar: true,
                owned: None,
                ..
            } if *object == v && *value != v => {}
            ExternCall { sig, args, .. }
                if sig.ret == tag::VOID && args.iter().filter(|a| **a == v).count() == 1 =>
            {
                let k = args.get(3..)?.iter().position(|a| *a == v)?;
                let (tag::STRUCT_MUT, id) = common::decode_tag_operand(*sig.params.get(k)?) else {
                    return None;
                };
                return Some((id, left));
            }
            _ => return None,
        }
    }
    None
}

// Recognize a full-width copy into a fresh native record. The destination
// never escapes as a pointer. Keep the caller's original source pointer and
// the same foreign contract (it must address size readable bytes).
pub(super) fn readback(pool: &Pool<'_>, f: &MirFunc) -> Option<(u32, i64)> {
    let ([input], [b]) = (f.params.as_slice(), f.blocks.as_slice()) else {
        return None;
    };
    if f.ty(*input) != MirTy::I64
        || f.ret_ty != Some(MirTy::HeapRef)
        || f.ret_hi_ty.is_some()
        || !f.ret_more_tys.is_empty()
    {
        return None;
    }
    let [
        init @ ..,
        LoadStatic { dest: x, slot: i },
        LoadStatic { dest: y, slot: j },
        LoadStatic { dest: z, slot: k },
        Const {
            dest: n,
            c: MirConst::I64(size),
        },
        ExternCall { sig, args, .. },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    let [enc, tag::INT, tag::INT] = sig.params.as_slice() else {
        return None;
    };
    let (tag::STRUCT_MUT, id) = common::decode_tag_operand(*enc) else {
        return None;
    };
    let native = sig.struct_layout(id)?;
    let layout = pool.startup.layouts.get(id as usize)?;
    if sig.symbol != "memcpy"
        || sig.variadic.is_some()
        || sig.ret != tag::INT
        || args.len() != 6
        || args[..3] != [*x, *y, *z]
        || args[4..] != [*input, *n]
        || !returns(b, args[3])
        || !pool
            .imports
            .iter()
            .zip(pool.slots)
            .any(|(name, slots)| *name == "memcpy" && *slots == [*i, *j, *k])
        || !(1..=4096).contains(size)
        || *size != i64::from(native.size)
        || native.size != layout.size
        || native.align != layout.align
        || layout.align > 8
        || common::flat_c_struct_fields(&pool.startup.layouts, id)? != native.fields
        || !native
            .fields
            .iter()
            .all(|(_, t)| matches!(*t, tag::INT | tag::UINT64 | tag::UINT32 | tag::INT32))
    {
        return None;
    }
    let mut ctor = f.clone();
    ctor.params.clear();
    ctor.blocks[0].insts.truncate(init.len());
    factory(&ctor, &pool.startup.layouts, id, true)?;
    Some((id, *size))
}

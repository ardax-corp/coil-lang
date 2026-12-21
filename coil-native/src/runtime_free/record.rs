//! Literal records lent to C for one call. The archive supplies field
//! names and layout. Slot order in a Coil record is lexical, while C
//! offsets follow declaration order. Reject nested or escaping borrows.
use super::*;
use MirInst::*;
use common::tag;
use std::collections::BTreeMap;

pub(super) fn pack(
    layout: &common::CStructLayout,
    stores: &[MirInst],
    constants: &BTreeMap<ValueId, i64>,
    empty: &BTreeSet<ValueId>,
) -> Option<Vec<i64>> {
    if !(1..=256).contains(&layout.size) || layout.align > 8 || layout.fields.len() != stores.len()
    {
        return None;
    }
    let mut bytes = vec![0u8; layout.size.next_multiple_of(8) as usize];
    for ((name, encoded), &offset) in layout.fields.iter().zip(&layout.offsets) {
        let slot = layout.fields.iter().filter(|(n, _)| n < name).count();
        let HeapFieldStore { value, scalar, .. } = stores.get(slot)? else {
            return None;
        };
        let (ty, _) = common::decode_tag_operand(*encoded);
        let n = match (ty, scalar) {
            (tag::INT32 | tag::UINT32, true) => 4,
            (tag::INT | tag::UINT64, true) => 8,
            (tag::CONST_STRUCTS | tag::STRINGS, false) if empty.contains(value) => continue,
            _ => return None,
        };
        let start = offset as usize;
        bytes
            .get_mut(start..start + n)?
            .copy_from_slice(&constants.get(value)?.to_le_bytes()[..n]);
    }
    bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|b| Some(i64::from_le_bytes(*b)))
        .collect()
}

// A complete, side-effect-free record factory can materialize its result
// directly in the caller. Larger records have only a packed prefix, so
// check every store against its MIR source, including the trailing fields.
pub(super) fn constants(f: &MirFunc, limit: usize) -> Option<Vec<(MirTy, i64)>> {
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    if !f.params.is_empty() || f.cleanup.is_some() || f.ret_ty != Some(MirTy::HeapRef) {
        return None;
    }
    let Some(Terminator::Return {
        lo: Some(v),
        hi: None,
        ref more,
    }) = b.term
    else {
        return None;
    };
    if !more.is_empty() {
        return None;
    }
    let mut values = BTreeMap::new();
    let mut body = b.insts.as_slice();
    while let [Const { dest, c }, rest @ ..] = body {
        let n = match c {
            MirConst::I64(n) => *n,
            MirConst::Bool(b) => i64::from(*b),
            MirConst::F64(bits) => *bits as i64,
        };
        values.insert(*dest, (c.ty(), n));
        body = rest;
    }
    let [
        Alloc {
            dest,
            kind: MirAllocKind::Object { type_id, nfields },
            kinds,
            elems,
        },
        GcBarrier {
            object,
            dest: record,
            kind: MirGcKind::Safepoint,
        },
        stores @ ..,
    ] = body
    else {
        return None;
    };
    if !common::is_record_type_id(*type_id)
        || !elems.is_empty()
        || dest != object
        || v != *record
        || stores.len() != *nfields as usize
        || !(1..=limit).contains(&stores.len())
        || *kinds
            != common::pack_word_kinds(std::iter::repeat_n(
                common::WORD_SCALAR,
                stores.len().min(common::PACKED_KIND_WORDS),
            ))
    {
        return None;
    }
    stores
        .iter()
        .enumerate()
        .map(|(slot, i)| {
            let HeapFieldStore {
                object,
                index,
                value,
                scalar: true,
                owned: None,
                ..
            } = i
            else {
                return None;
            };
            if object != record || *index as usize != slot {
                return None;
            }
            values.get(value).copied()
        })
        .collect()
}

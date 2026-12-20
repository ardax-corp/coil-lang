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

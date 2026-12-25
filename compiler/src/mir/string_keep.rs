//! Keep sites for strings (string-slices plan, step 2).
//!
//! A slice longer than `INLINE_MAX` of a shared string is a view: it keeps
//! the whole buffer alive (`machine::memory::StrData::slice`). That is
//! right while the slice lives in a frame, and wrong when a small piece of a
//! big input (a field of a file read) is stored for good. So every place
//! that keeps a `string` past the body (a field, an element, a push, a
//! new object's or variant's or closure's word, a static) stores
//! `string_keep(s)` instead of `s`: `s` itself, or `s` compacted when it is
//! a view of a buffer more than `KEEP_RETAIN_MAX` times its length. The call
//! takes an owner of `s` and returns one of its result (`rc_insert` moves a
//! dying word into it); native code calls it only for a view.
//!
//! The words are those HIR lowering marked as `string`
//! ([`MirFunc::string_words`]); string literals are interned and never
//! views, so they store as they are. A shared generic body's `T` word is
//! not marked: its stores keep views (the host natives that store map keys
//! are not covered either).

use rustc_hash::FxHashSet as HashSet;

use super::func::MirFunc;
use super::inst::{MirInst, ValueId};
use super::ty::MirTy;

/// Route every kept `string` word of `func` through `string_keep`.
pub fn insert(func: &mut MirFunc) {
    let words = std::mem::take(&mut func.string_words);
    if words.is_empty() {
        return;
    }
    let literals: HashSet<ValueId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| match i {
            MirInst::String { dest, .. } => Some(*dest),
            _ => None,
        })
        .collect();
    let kept = |v: &ValueId| words.contains(v) && !literals.contains(v);
    let id = common::STRING_KEEP_ID;
    for bi in 0..func.blocks.len() {
        let insts = std::mem::take(&mut func.blocks[bi].insts);
        let mut out = Vec::with_capacity(insts.len());
        for mut inst in insts {
            let slots: Vec<&mut ValueId> = match &mut inst {
                MirInst::ArrayPush { value, .. } | MirInst::StoreIndex { value, .. } | MirInst::StoreStatic { value, .. } => vec![value],
                MirInst::HeapFieldStore { value, scalar: false, .. } => vec![value],
                MirInst::Alloc { elems, .. } => elems.iter_mut().collect(),
                _ => Vec::new(),
            };
            for slot in slots {
                if !kept(slot) {
                    continue;
                }
                let dest = ValueId(func.types.len() as u32);
                func.types.push(MirTy::HeapRef);
                out.push(MirInst::HostInvoke { dest, dest_hi: None, native_id: id, layout: 0, args: vec![*slot] });
                *slot = dest;
            }
            out.push(inst);
        }
        func.blocks[bi].insts = out;
    }
}

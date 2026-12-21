//! Scalar replacement of an exclusive static vector in main. Only entry
//! block pushes and replacements with fresh linear elements are eligible.
//! Keep the original constructors and route each release through the same
//! ownership proof and Coil drop bodies as ordinary lexical owners.
use super::*;
use MirInst::*;
use std::collections::BTreeMap;

pub(super) fn lower(f: &mut MirFunc, slots: &BTreeSet<u32>) -> Option<()> {
    let mut uses = vec![0usize; f.types.len()];
    let mut constants = BTreeMap::new();
    let mut fresh = BTreeSet::new();
    for b in &f.blocks {
        let term = b.term.as_ref()?;
        if term.successors().any(|t| t == f.entry) {
            return None;
        }
        for v in b
            .insts
            .iter()
            .flat_map(MirInst::operands)
            .chain(term.uses())
        {
            uses[v.index()] += 1;
        }
        for i in &b.insts {
            if let Const {
                dest,
                c: MirConst::I64(n),
            } = i
            {
                constants.insert(*dest, usize::try_from(*n).ok());
            }
        }
        for pair in b.insts.windows(2) {
            if let [
                Alloc {
                    dest,
                    kind: MirAllocKind::Object { nfields: 1, .. },
                    ..
                },
                GcBarrier {
                    object, dest: v, ..
                },
            ] = pair
                && dest == object
                && uses[dest.index()] == 1
            {
                fresh.insert(*v);
            }
        }
    }
    let mut active = None;
    let mut elements = Vec::new();
    let mut retired = Vec::new();
    let mut created = Vec::new();
    let entry = f.entry.index();
    for n in std::iter::once(entry).chain((0..f.blocks.len()).filter(|i| *i != entry)) {
        let b = &mut f.blocks[n];
        let old = std::mem::take(&mut b.insts);
        let mut seq = &old[..];
        let mut loads = BTreeMap::new();
        let mut writing = false;
        while let Some((i, rest)) = seq.split_first() {
            seq = rest;
            match i {
                LoadStatic { slot, dest } if slots.contains(slot) => {
                    if uses[dest.index()] != 1 || *active.get_or_insert(*slot) != *slot {
                        return None;
                    }
                    if let [
                        Cow {
                            src,
                            dest: copy,
                            unique: true,
                            field: None,
                        },
                        GcBarrier {
                            object, dest: gc, ..
                        },
                        StoreStatic {
                            slot: to,
                            value,
                            dest: unused,
                        },
                        tail @ ..,
                    ] = rest
                        && src == dest
                        && copy == object
                        && value == gc
                        && to == slot
                    {
                        if n != entry
                            || writing
                            || uses[unused.index()] != 0
                            || uses[copy.index()] != 1
                            || uses[gc.index()] != 1
                        {
                            return None;
                        }
                        writing = true;
                        seq = tail;
                    } else {
                        loads.insert(*dest, elements.len());
                    }
                }
                ArrayPush {
                    array,
                    value,
                    dest,
                    owned: None,
                } if loads.remove(array) == Some(elements.len()) => {
                    let [
                        GcBarrier {
                            object,
                            dest: unused,
                            ..
                        },
                        tail @ ..,
                    ] = rest
                    else {
                        return None;
                    };
                    if !writing
                        || dest != object
                        || uses[dest.index()] != 1
                        || uses[unused.index()] != 0
                        || !fresh.remove(value)
                        || uses[value.index()] != 2
                    {
                        return None;
                    }
                    writing = false;
                    elements.push(*value);
                    created.push(*value);
                    seq = tail;
                }
                StoreIndex {
                    array,
                    value,
                    index,
                    dest,
                    scalar: false,
                    owned: None,
                    ..
                } if loads.remove(array) == Some(elements.len()) => {
                    if !writing
                        || uses[dest.index()] != 0
                        || !fresh.remove(value)
                        || uses[value.index()] != 2
                    {
                        return None;
                    }
                    let slot = elements.get_mut(constants.get(index).copied()??)?;
                    retired.push(std::mem::replace(slot, *value));
                    created.push(*value);
                    writing = false;
                }
                ArrayLen { dest, array } if loads.remove(array) == Some(elements.len()) => {
                    b.insts.push(Const {
                        dest: *dest,
                        c: MirConst::I64(elements.len() as i64),
                    });
                }
                Index {
                    dest, array, index, ..
                } if loads.remove(array) == Some(elements.len()) => {
                    let [
                        ProductLoad {
                            object,
                            slot: 0,
                            dest: field,
                        },
                        tail @ ..,
                    ] = rest
                    else {
                        return None;
                    };
                    if object != dest || uses[dest.index()] != 1 {
                        return None;
                    }
                    let value = elements.get(constants.get(index).copied()??)?;
                    b.insts.push(ProductLoad {
                        object: *value,
                        dest: *field,
                        slot: 0,
                    });
                    seq = tail;
                }
                StoreStatic { slot, .. } if slots.contains(slot) => return None,
                _ => b.insts.push(i.clone()),
            }
        }
        if writing || !loads.is_empty() {
            return None;
        }
    }
    // Deferred zero-count candidates precede the remaining live owners.
    // Restrict this to a single homogeneous run, without aliases or reuse.
    let live: BTreeSet<_> = elements.into_iter().collect();
    retired.extend(created.into_iter().rev().filter(|v| live.contains(v)));
    for b in &mut f.blocks {
        if matches!(b.term, Some(Terminator::Return { .. })) {
            for &value in &retired {
                let dest = ValueId(f.types.len() as u32);
                f.types.push(MirTy::I64);
                b.insts.push(KeepAlive { value, dest });
            }
        }
    }
    Some(())
}

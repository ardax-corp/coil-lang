//! Sequential, non-escaping channel endpoints. Only records with two
//! integers and a static float buffer can enter a queue. Transfer the
//! scalar fields and the stable base, never a pointer into a caller frame.
use super::*;

impl Startup {
    pub fn register_channel(&mut self, slot: u32, f: &MirFunc) -> bool {
        let [b] = f.blocks.as_slice() else {
            return false;
        };
        let [
            i @ HostInvoke {
                dest,
                dest_hi: None,
                layout: 2,
                args,
                ..
            },
        ] = b.insts.as_slice()
        else {
            return false;
        };
        f.params.is_empty()
            && f.cleanup.is_none()
            && args.is_empty()
            && host(i, "thread_channel")
            && returns(b, *dest)
            && self.channels.insert(slot)
    }
}

#[derive(Clone, Copy)]
enum Item {
    Ends(ValueId),
    Packet([ValueId; 3]),
}

// A niche payload is usable only on the unique zero-tag edge.
pub(super) fn success(
    rest: &[MirInst],
    term: &Terminator,
    value: ValueId,
    preds: &[usize],
) -> Option<BlockId> {
    let [
        Const {
            dest: one,
            c: MirConst::I64(1),
        },
        Bin {
            dest: bit,
            op: MirBinOp::BitAnd,
            lhs,
            rhs,
            ..
        },
        Const {
            dest: zero,
            c: MirConst::I64(0),
        },
        Cmp {
            dest: test,
            op: MirCmpOp::Ne,
            lhs: x,
            rhs: y,
            ..
        },
    ] = rest
    else {
        return None;
    };
    let Terminator::Br {
        cond, not_taken, ..
    } = term
    else {
        return None;
    };
    ((value, one, bit, zero, test) == (*lhs, rhs, x, y, cond) && preds[not_taken.index()] == 1)
        .then_some(*not_taken)
}

pub(super) fn lower(
    startup: &Startup,
    f: &mut MirFunc,
    bodies: &[NativeBody],
) -> Option<BTreeSet<ValueId>> {
    let mut uses = vec![0usize; f.types.len()];
    let mut preds = vec![0usize; f.blocks.len()];
    let mut constants = BTreeMap::new();
    for b in &f.blocks {
        let term = b.term.as_ref()?;
        for v in b.insts.iter().flat_map(|i| i.operands()).chain(term.uses()) {
            uses[v.index()] += 1;
        }
        for id in term.successors() {
            preds[id.index()] += 1;
        }
        for i in &b.insts {
            if let Const {
                dest,
                c: MirConst::I64(n),
            } = i
            {
                constants.insert(*dest, *n);
            }
        }
    }
    let mut calls = BTreeSet::new();
    let mut pending = BTreeMap::new();
    let mut products = BTreeMap::new();
    let mut tx = BTreeMap::new();
    let mut rx = BTreeMap::new();
    let mut buffers = BTreeMap::new();
    let mut hidden = BTreeSet::new();
    for b in &mut f.blocks {
        let insts = std::mem::take(&mut b.insts);
        let out = &mut b.insts;
        let mut left = insts.as_slice();
        while let Some((i, rest)) = left.split_first() {
            let mut call = |out: &mut Vec<MirInst>, dest, name: &str, args: &[ValueId]| {
                calls.insert(dest);
                out.push(direct(dest, name, args));
            };
            match i {
                LoadStatic { dest, slot } if startup.channels.contains(slot) => {
                    let id = startup.channels.iter().position(|s| s == slot)?;
                    let index = constant(&mut f.types, out, id as i64);
                    let q = fresh(&mut f.types);
                    call(out, q, "rf_queue", &[index]);
                    f.types[dest.index()] = MirTy::I64;
                    out.push(Const {
                        dest: *dest,
                        c: MirConst::I64(0),
                    });
                    let next = success(rest, b.term.as_ref()?, *dest, &preds)?;
                    pending.insert(*dest, (next, Item::Ends(q)));
                }
                StoreStatic { slot, .. } if startup.channels.contains(slot) => return None,
                Cast {
                    dest,
                    src,
                    kind: MirCastKind::Word,
                    to: MirTy::HeapRef,
                } if pending.contains_key(src) => {
                    let (next, item) = pending.remove(src)?;
                    if b.id != next || uses[src.index()] != 2 {
                        return None;
                    }
                    products.insert(*dest, item);
                    hidden.insert(*dest);
                }
                ProductLoad { dest, object, slot } if products.contains_key(object) => {
                    match (products[object], slot) {
                        (Item::Ends(q), 0) => {
                            tx.insert(*dest, q);
                        }
                        (Item::Ends(q), 1) => {
                            rx.insert(*dest, q);
                        }
                        (Item::Packet(values), 0 | 1) if f.types[dest.index()] == MirTy::I64 => {
                            out.push(cleanup::copy(*dest, values[*slot as usize]));
                            left = rest;
                            continue;
                        }
                        (Item::Packet(values), 2) => {
                            buffers.insert(*dest, values[2]);
                        }
                        _ => return None,
                    }
                    hidden.insert(*dest);
                }
                LoadStatic { dest: sample, slot }
                    if startup.buffers.ranges.contains_key(slot)
                        && matches!(
                            rest.first(),
                            Some(Alloc {
                                kind: MirAllocKind::Object { nfields: 3, .. },
                                ..
                            })
                        ) =>
                {
                    let [
                        Alloc {
                            dest: raw,
                            kind:
                                MirAllocKind::Object {
                                    type_id,
                                    nfields: 3,
                                },
                            elems,
                            kinds,
                        },
                        GcBarrier {
                            dest: owner,
                            object,
                            kind: MirGcKind::Safepoint,
                        },
                        HeapFieldStore {
                            object: a,
                            index: 0,
                            value: x,
                            scalar: true,
                            owned: None,
                            dest: d0,
                        },
                        HeapFieldStore {
                            object: c,
                            index: 1,
                            value: y,
                            scalar: true,
                            owned: None,
                            dest: d1,
                        },
                        HeapFieldStore {
                            object: d,
                            index: 2,
                            value: z,
                            scalar: false,
                            owned: None,
                            dest: d2,
                        },
                        send @ HostInvoke {
                            args,
                            layout: 1,
                            dest,
                            dest_hi: None,
                            ..
                        },
                        tail @ ..,
                    ] = rest
                    else {
                        return None;
                    };
                    let [sender, payload] = args.as_slice() else {
                        return None;
                    };
                    if !host(send, "thread_send")
                        || !elems.is_empty()
                        || startup.registry.has_drop(*type_id)
                        || *kinds
                            != common::pack_word_kinds([
                                common::WORD_SCALAR,
                                common::WORD_SCALAR,
                                common::WORD_POINTER,
                            ])
                        || raw != object
                        || [a, c, d, payload] != [owner; 4]
                        || sample != z
                        || [x, y].iter().any(|v| f.types[v.index()] != MirTy::I64)
                        || [d0, d1, d2].iter().any(|v| uses[v.index()] != 0)
                        || !(uses[dest.index()] == 0
                            || (uses[dest.index()] == 1
                                && matches!(tail, [Unary{op:MirUnaryOp::Not,src,..}] if src == dest)))
                    {
                        return None;
                    }
                    hidden.extend([*sample, *raw, *owner]);
                    let base =
                        constant(&mut f.types, out, i64::from(startup.buffers.ranges[slot].0));
                    f.types[dest.index()] = MirTy::I64;
                    call(
                        out,
                        *dest,
                        "coil_bootstrap_rf_push",
                        &[*tx.get(sender)?, *x, *y, base],
                    );
                    left = tail;
                    continue;
                }
                HostInvoke {
                    args,
                    dest,
                    dest_hi: None,
                    layout: 1,
                    ..
                } if host(i, "thread_close") && uses[dest.index()] == 0 => {
                    f.types[dest.index()] = MirTy::I64;
                    call(
                        out,
                        *dest,
                        "coil_bootstrap_rf_shut",
                        &[*tx.get(args.first()?)?],
                    );
                }
                HostInvoke {
                    args,
                    dest,
                    dest_hi: None,
                    layout: 2,
                    ..
                } if host(i, "thread_try_recv") => {
                    let q = *rx.get(args.first()?)?;
                    f.types[dest.index()] = MirTy::I64;
                    call(out, *dest, "coil_bootstrap_rf_pop", &[q]);
                    let next = success(rest, b.term.as_ref()?, *dest, &preds)?;
                    let values = std::array::from_fn(|j| {
                        let index = constant(&mut f.types, out, j as i64);
                        let word = fresh(&mut f.types);
                        call(out, word, "rf_received", &[q, index]);
                        word
                    });
                    pending.insert(*dest, (next, Item::Packet(values)));
                }
                Call {
                    dest,
                    target,
                    dest_hi: None,
                    args,
                    dest_more,
                } if args.first().is_some_and(|v| buffers.contains_key(v))
                    && dest_more.is_empty() =>
                {
                    let [object, index, tail @ ..] = args.as_slice() else {
                        return None;
                    };
                    let n = u32::try_from(*constants.get(index)?).ok()?;
                    if n >= startup.buffers.ranges.values().map(|p| p.1).min()? {
                        return None;
                    }
                    buffers::access(bodies, *target, !tail.is_empty())?;
                    let at = fresh(&mut f.types);
                    out.push(Bin {
                        dest: at,
                        op: MirBinOp::Add,
                        ty: MirTy::I64,
                        lhs: buffers[object],
                        rhs: *index,
                    });
                    match tail {
                        [] if f.types[dest.index()] == MirTy::F64 => {
                            call(out, *dest, "rf_get_word", &[at])
                        }
                        [v] if f.types[v.index()] == MirTy::F64
                            && f.types[dest.index()] == MirTy::I64 =>
                        {
                            call(out, *dest, "rf_set_word", &[at, *v])
                        }
                        _ => return None,
                    }
                }
                _ => out.push(i.clone()),
            }
            left = rest;
        }
    }
    // Only the tag can be inspected when the payload is discarded.
    if pending.keys().any(|v| uses[v.index()] != 1) {
        return None;
    }
    // Include backedges and terminators: no erased object may escape.
    for b in &f.blocks {
        if b.insts
            .iter()
            .flat_map(|i| i.operands())
            .chain(b.term.as_ref()?.uses())
            .any(|v| hidden.contains(&v))
        {
            return None;
        }
    }
    Some(calls)
}

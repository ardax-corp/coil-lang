//! Sequential, non-escaping channel endpoints. Only records with two
//! integers and a checked float buffer can enter a queue. Dynamic samples
//! are retained by the node, then adopted by the receiving frame.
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
    pool: &mut Pool,
    f: &mut MirFunc,
    bodies: &[NativeBody],
    views: &mut Views,
) -> Option<BTreeSet<ValueId>> {
    let startup = pool.startup;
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
                Call {
                    dest,
                    target,
                    args,
                    dest_hi: None,
                    dest_more,
                } if args.len() == 1
                    && dest_more.is_empty()
                    && constants
                        .get(&args[0])
                        .is_some_and(|n| (0..=1048576).contains(n))
                    && buffers::constructor(bodies, *target, &startup.registry).is_some() =>
                {
                    let slot = views.slot(&mut f.types);
                    let token = fresh(&mut f.types);
                    call(out, token, "coil_bootstrap_rf_samples", &[slot, args[0]]);
                    hidden.insert(*dest);
                    buffers.insert(*dest, token);
                }
                LoadStatic { dest: sample, slot } if startup.buffers.ranges.contains_key(slot) => {
                    let (base, len) = startup.buffers.ranges[slot];
                    let packed = i64::from(base) | (i64::from(i32::try_from(len).ok()?) << 32);
                    buffers.insert(*sample, constant(&mut f.types, out, packed));
                    hidden.insert(*sample);
                }
                Alloc {
                    kind: MirAllocKind::Object { nfields: 3, .. },
                    ..
                } if matches!(left.get(4),Some(HeapFieldStore{value,..}) if buffers.contains_key(value)) =>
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
                    ] = left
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
                        || [x, y].iter().any(|v| f.types[v.index()] != MirTy::I64)
                        || [d0, d1, d2].iter().any(|v| uses[v.index()] != 0)
                        || !(uses[dest.index()] == 0
                            || (uses[dest.index()] == 1
                                && matches!(tail, [Unary{op:MirUnaryOp::Not,src,..}] if src == dest)))
                    {
                        return None;
                    }
                    hidden.extend([*raw, *owner]);
                    let base = *buffers.get(z)?;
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
                    let slot = views.slot(&mut f.types);
                    call(out, *dest, "coil_bootstrap_rf_pop", &[q, slot]);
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
                    let store = !tail.is_empty();
                    buffers::access(bodies, *target, store)?;
                    let fmt = diagnostic(pool, bodies, *target, store)?;
                    let key = constant(&mut f.types, out, fmt);
                    let line = fresh(&mut f.types);
                    call(out, line, "rf_literal", &[key]);
                    let set = constant(&mut f.types, out, i64::from(store));
                    let v = match tail {
                        [] if f.types[dest.index()] == MirTy::F64 => set,
                        [v] if f.types[v.index()] == MirTy::F64
                            && f.types[dest.index()] == MirTy::I64 =>
                        {
                            *v
                        }
                        _ => return None,
                    };
                    call(
                        out,
                        *dest,
                        "rf_sample",
                        &[buffers[object], *index, line, set, v],
                    );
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

// Validate the prelude failure arm too. The adapter receives only this
// compiler-generated format, with literal percent signs escaped in paths.
fn diagnostic(pool: &mut Pool, bodies: &[NativeBody], target: Label, store: bool) -> Option<i64> {
    let get = |label| {
        bodies
            .iter()
            .find(|b| b.entry == Some(label))
            .map(|b| &b.mir)
    };
    let f = get(target)?;
    let [receiver, index, ..] = f.params.as_slice() else {
        return None;
    };
    let [entry, fail, _] = f.blocks.as_slice() else {
        return None;
    };
    if !matches!(entry.term,Some(Terminator::Br{taken,..}) if taken==fail.id)
        || !matches!(fail.term, Some(Terminator::Unreachable))
    {
        return None;
    }
    let [
        String { idx, dest: op },
        ProductLoad {
            object,
            slot: 1,
            dest: n,
        },
        Call {
            target: report,
            args,
            ..
        },
    ] = fail.insts.as_slice()
    else {
        return None;
    };
    let operation = if store { "set" } else { "get" };
    if object != receiver
        || args.as_slice() != [*op, *index, *n]
        || pool.strings.get(*idx as usize)? != operation
    {
        return None;
    }
    let reporter = get(*report)?;
    let [b] = reporter.blocks.as_slice() else {
        return None;
    };
    let [
        String { idx, .. },
        Call { .. },
        Const {
            c: MirConst::I64(0),
            ..
        },
        Call { .. },
        Call { .. },
        Call { .. },
        Call { dest: message, .. },
        Panic {
            dest,
            msg,
            explicit: true,
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    let pattern = pool.strings.get(*idx as usize)?;
    if message != msg
        || reporter.name != "thread_locks::out_of_range"
        || pattern != "SharedBuffer::%s: index %i out of range for length %i"
    {
        return None;
    }
    let loc = reporter
        .op_locs
        .get(dest)
        .or_else(|| reporter.value_locs.get(dest))
        .and_then(|l| pool.startup.debug.location(*l))
        .map(|s| s.replace('%', "%%"));
    let line = common::panic_header(
        &pattern.replace("%s", operation).replace("%i", "%lld"),
        loc.as_deref(),
    );
    if line.len() > 900 || line.contains('\0') {
        return None;
    }
    let key = pool.values.len() as i64;
    pool.values.push(line);
    Some(key)
}

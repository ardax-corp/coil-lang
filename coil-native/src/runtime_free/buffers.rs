//! Process-lifetime atomic cells and fixed-size float buffers with constant
//! initialization and no user drop. Each static has its own storage in the
//! executable. Only validated operations may access these cells. No handle,
//! address or heap teardown can escape.
use super::*;
use MirInst::*;
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Buffers {
    // Source static -> first private word and element count.
    pub(super) ranges: BTreeMap<u32, (u32, u32)>,
    words: u32,
    atomics: BTreeSet<u32>,
}

fn body(bodies: &[NativeBody], label: Label) -> Option<&MirFunc> {
    let f = &bodies.iter().find(|b| b.entry == Some(label))?.mir;
    (f.cleanup.is_none()
        && f.ret_hi_ty.is_none()
        && f.ret_more_tys.is_empty()
        && f.entry.index() == 0)
        .then_some(f)
}

fn returns(b: &MirBlock, value: ValueId) -> bool {
    matches!(&b.term, Some(Terminator::Return { lo:Some(v),hi:None,more }) if *v==value && more.is_empty())
}

// The prelude's BufferElement implementation must supply the float kind.
// Check the whole body, including the call which supplies the kind.
fn float_kind(bodies: &[NativeBody], call: &MirInst) -> Option<ValueId> {
    let Call {
        dest,
        target,
        args,
        dest_hi: None,
        dest_more,
    } = call
    else {
        return None;
    };
    let f = body(bodies, *target)?;
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let [
        Const {
            dest: v,
            c: MirConst::I64(1),
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    (args.is_empty() && dest_more.is_empty() && f.ret_ty == Some(MirTy::I64) && returns(b, *v))
        .then_some(*dest)
}

// These checks describe only the reachable path. Length is statically
// nonnegative, so both the constructor guard and the class invariant hold.
pub(super) fn constructor(bodies: &[NativeBody], label: Label, registry: &Registry) -> Option<()> {
    let f = body(bodies, label)?;
    let [n] = f.params.as_slice() else {
        return None;
    };
    let [entry, _, make, _, done] = f.blocks.as_slice() else {
        return None;
    };
    let [
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        Cmp {
            dest: neg,
            op: MirCmpOp::Lt,
            ty: MirTy::I64,
            lhs,
            rhs,
        },
    ] = entry.insts.as_slice()
    else {
        return None;
    };
    if f.ret_ty != Some(MirTy::HeapRef)
        || f.ty(*n) != MirTy::I64
        || lhs != n
        || rhs != z
        || !matches!(entry.term,Some(Terminator::Br{cond,not_taken,..}) if cond==*neg && not_taken==make.id)
    {
        return None;
    }
    let [
        kind,
        HostInvoke {
            dest: cells,
            native_id: common::THREAD_BUFFER_NEW_ID,
            args,
            dest_hi: None,
            ..
        },
        Alloc {
            dest: raw,
            kind:
                MirAllocKind::Object {
                    type_id,
                    nfields: 2,
                },
            elems,
            kinds,
        },
        GcBarrier {
            object,
            dest: owner,
            kind: MirGcKind::Safepoint,
        },
        HeapFieldStore {
            object: a,
            index: 0,
            value: first,
            scalar: false,
            owned: None,
            ..
        },
        HeapFieldStore {
            object: b,
            index: 1,
            value: second,
            scalar: true,
            owned: None,
            ..
        },
        ProductLoad {
            dest: len,
            object: c,
            slot: 1,
        },
        Const {
            dest: zero,
            c: MirConst::I64(0),
        },
        Cmp {
            dest: ok,
            op: MirCmpOp::Ge,
            ty: MirTy::I64,
            lhs: x,
            rhs: y,
        },
    ] = make.insts.as_slice()
    else {
        return None;
    };
    (args.as_slice() == [*n, float_kind(bodies, kind)?]
        && elems.is_empty()
        && *kinds == common::pack_word_kinds([common::WORD_POINTER, common::WORD_SCALAR])
        && !registry.has_drop(*type_id)
        && raw == object
        && a == owner
        && b == owner
        && c == owner
        && first == cells
        && second == n
        && len == x
        && zero == y
        && matches!(make.term,Some(Terminator::Br{cond,taken,..}) if cond==*ok && taken==done.id)
        && done.insts.is_empty()
        && returns(done, *owner))
    .then_some(())
}

// The index check must guard exactly the prelude's get or set primitive.
// It is removed only after the caller proves this particular index is valid.
pub(super) fn access(bodies: &[NativeBody], label: Label, store: bool) -> Option<()> {
    let f = body(bodies, label)?;
    let [receiver, index, rest @ ..] = f.params.as_slice() else {
        return None;
    };
    let [entry, _, op] = f.blocks.as_slice() else {
        return None;
    };
    let [
        ProductLoad {
            dest: len,
            object,
            slot: 1,
        },
        Cmp {
            dest: test,
            op: MirCmpOp::UGe,
            ty: MirTy::I64,
            lhs,
            rhs,
        },
    ] = entry.insts.as_slice()
    else {
        return None;
    };
    if object != receiver
        || lhs != index
        || rhs != len
        || f.ty(*receiver) != MirTy::HeapRef
        || f.ty(*index) != MirTy::I64
        || !matches!(entry.term,Some(Terminator::Br{cond,not_taken,..}) if cond==*test && not_taken==op.id)
    {
        return None;
    }
    let [
        ProductLoad {
            dest: cells,
            object,
            slot: 0,
        },
        tail @ ..,
    ] = op.insts.as_slice()
    else {
        return None;
    };
    if object != receiver {
        return None;
    }
    match (store, rest, tail) {
        (
            false,
            [],
            [
                kind,
                HostInvoke {
                    dest,
                    native_id: common::THREAD_BUFFER_GET_ID,
                    args,
                    dest_hi: None,
                    ..
                },
            ],
        ) => (f.ret_ty == Some(MirTy::F64)
            && args.as_slice() == [*cells, *index, float_kind(bodies, kind)?]
            && returns(op, *dest))
        .then_some(()),
        (
            true,
            [value],
            [
                Cast {
                    dest: bits,
                    src,
                    kind: MirCastKind::Word,
                    to: MirTy::I64,
                },
                kind,
                HostInvoke {
                    native_id: common::THREAD_BUFFER_SET_ID,
                    args,
                    dest_hi: None,
                    ..
                },
                Const {
                    dest: zero,
                    c: MirConst::I64(0),
                },
            ],
        ) => (f.ret_ty == Some(MirTy::I64)
            && f.ty(*value) == MirTy::F64
            && value == src
            && args.as_slice() == [*cells, *index, *bits, float_kind(bodies, kind)?]
            && returns(op, *zero))
        .then_some(()),
        _ => None,
    }
}

impl Startup {
    /// A linked static owns the storage for the entire process. A distinct
    /// range belongs to each initializer, even for identical constructors.
    pub fn register_buffer(
        &mut self,
        slot: u32,
        first_private: u32,
        init: &MirFunc,
        bodies: &[NativeBody],
    ) -> Option<()> {
        if !init.params.is_empty()
            || init.cleanup.is_some()
            || init.ret_ty != Some(MirTy::HeapRef)
            || self.buffers.ranges.contains_key(&slot)
            || self.buffers.atomics.contains(&slot)
        {
            return None;
        }
        // Let the ordinary MIR pass evaluate closed capacity expressions.
        // Accept only a run of proven integer constants before construction.
        // An unresolved check, side effect or arithmetic trap must still reject.
        let mut folded;
        let [block] = init.blocks.as_slice() else {
            return None;
        };
        let b = if block.insts.iter().any(|i| matches!(i, Bin { .. })) {
            folded = init.clone();
            native_mir::sccp(&mut folded);
            folded.verify().ok()?;
            let [b] = folded.blocks.as_slice() else {
                return None;
            };
            b
        } else {
            block
        };
        let prefix = b
            .insts
            .iter()
            .take_while(|i| {
                matches!(
                    i,
                    Const {
                        c: MirConst::I64(_),
                        ..
                    }
                )
            })
            .count();
        let [
            Const {
                dest: n,
                c: MirConst::I64(length),
            },
            Call {
                dest: owner,
                target,
                dest_hi: None,
                args,
                dest_more,
            },
            tail @ ..,
        ] = b.insts.get(prefix.checked_sub(1)?..)?
        else {
            return None;
        };
        if args.as_slice() != [*n] || !dest_more.is_empty() || !returns(b, *owner) {
            return None;
        }
        if tail.is_empty() && atomic_constructor(bodies, *target, &self.registry).is_some() {
            self.buffers.atomics.insert(slot);
            self.scalars.insert(slot, *length as u64);
            return Some(());
        }
        // A one-call forwarding constructor preserves its exact input
        // and result. Validate the underlying constructor as usual.
        let helper = body(bodies, *target)?;
        let actual = if let [block] = helper.blocks.as_slice()
            && let [
                Call {
                    target: inner,
                    args,
                    dest,
                    dest_hi: None,
                    dest_more,
                },
            ] = block.insts.as_slice()
            && helper.ret_ty == Some(MirTy::HeapRef)
            && helper.params.len() == 1
            && helper.ty(helper.params[0]) == MirTy::I64
            && args == &helper.params
            && dest_more.is_empty()
            && returns(block, *dest)
        {
            *inner
        } else {
            *target
        };
        constructor(bodies, actual, &self.registry)?;
        let len = u32::try_from(*length).ok()?;
        let next = self.buffers.words.checked_add(len)?;
        // Bound the executable's static data rather than expanding an arbitrary
        // user-specified heap allocation into the compiler's memory.
        if next > 65536 {
            return None;
        }
        let base = first_private.checked_add(self.buffers.words)?;
        base.checked_add(len)?;
        let mut tail = tail;
        let mut data = vec![0; len as usize];
        while !tail.is_empty() {
            let [
                Const {
                    dest: i,
                    c: MirConst::I64(index),
                },
                Const {
                    dest: x,
                    c: MirConst::F64(bits),
                },
                Call {
                    target,
                    args,
                    dest_hi: None,
                    dest_more,
                    ..
                },
                rest @ ..,
            ] = tail
            else {
                return None;
            };
            if args.as_slice() != [*owner, *i, *x] || !dest_more.is_empty() {
                return None;
            }
            access(bodies, *target, true)?;
            *data.get_mut(usize::try_from(*index).ok()?)? = *bits;
            tail = rest;
        }
        self.buffers.ranges.insert(slot, (base, len));
        self.buffers.words = next;
        self.scalars.extend((base..).zip(data));
        Some(())
    }
}

impl Buffers {
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty() && self.atomics.is_empty()
    }

    pub(super) fn lower(&self, f: &mut MirFunc, bodies: &[NativeBody]) -> Option<()> {
        if self.is_empty() {
            return Some(());
        }
        let mut refs = BTreeMap::new();
        let mut indices = BTreeMap::new();
        for i in f.blocks.iter().flat_map(|b| &b.insts) {
            match i {
                LoadStatic { dest, slot } if self.ranges.contains_key(slot) => {
                    if f.ty(*dest) != MirTy::HeapRef {
                        return None;
                    }
                    refs.insert(*dest, self.ranges[slot]);
                }
                StoreStatic { slot, .. } if self.ranges.contains_key(slot) => return None,
                Const {
                    dest,
                    c: MirConst::I64(v),
                } => {
                    indices.insert(*dest, *v);
                }
                _ => (),
            }
        }
        if refs.is_empty() {
            return Some(());
        }
        for b in &mut f.blocks {
            if b.term.as_ref()?.uses().any(|v| refs.contains_key(&v)) {
                return None;
            }
            for i in std::mem::take(&mut b.insts) {
                match &i {
                    LoadStatic { dest, .. } if refs.contains_key(dest) => (),
                    Call {
                        dest,
                        target,
                        args,
                        dest_hi: None,
                        dest_more,
                    } if args.first().is_some_and(|a| refs.contains_key(a))
                        && dest_more.is_empty() =>
                    {
                        let [receiver, index, tail @ ..] = args.as_slice() else {
                            return None;
                        };
                        let (base, len) = refs[receiver];
                        let at = u32::try_from(*indices.get(index)?).ok()?;
                        if at >= len {
                            return None;
                        }
                        let slot = base + at;
                        match tail {
                            [] if f.types[dest.index()] == MirTy::F64 => {
                                access(bodies, *target, false)?;
                                b.insts.push(LoadStatic { dest: *dest, slot });
                            }
                            [value]
                                if f.types[value.index()] == MirTy::F64
                                    && f.types[dest.index()] == MirTy::I64 =>
                            {
                                access(bodies, *target, true)?;
                                let token = ValueId(f.types.len() as u32);
                                f.types.push(MirTy::Bool);
                                b.insts.push(StoreStatic {
                                    dest: token,
                                    slot,
                                    value: *value,
                                });
                                b.insts.push(Const {
                                    dest: *dest,
                                    c: MirConst::I64(0),
                                });
                            }
                            _ => return None,
                        }
                    }
                    _ if i.operands().iter().any(|v| refs.contains_key(v)) => return None,
                    _ => b.insts.push(i),
                }
            }
        }
        Some(())
    }
}

impl AtomicWord {
    pub(crate) fn decode(id: u16, arity: usize) -> Option<Self> {
        Self::OPS
            .iter()
            .find(|(_, n, a, _)| (*n, *a) == (id, arity))
            .map(|x| x.0)
    }

    fn symbol(self) -> &'static str {
        Self::OPS.iter().find(|x| x.0 == self).unwrap().3
    }
}

fn atomic_constructor(bodies: &[NativeBody], label: Label, registry: &Registry) -> Option<()> {
    let f = body(bodies, label)?;
    let [initial] = f.params.as_slice() else {
        return None;
    };
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let [
        HostInvoke {
            dest: cell,
            dest_hi: None,
            native_id: common::THREAD_ATOMIC_NEW_ID,
            layout: 0,
            args,
        },
        Alloc {
            dest: raw,
            kind:
                MirAllocKind::Object {
                    type_id,
                    nfields: 1,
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
            object: instance,
            index: 0,
            value,
            scalar: false,
            owned: None,
            ..
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    (f.ty(*initial) == MirTy::I64
        && f.ret_ty == Some(MirTy::HeapRef)
        && args == &f.params
        && elems.is_empty()
        && *kinds == common::pack_word_kinds([common::WORD_POINTER])
        && !registry.has_drop(*type_id)
        && object == raw
        && instance == owner
        && value == cell
        && returns(b, *owner))
    .then_some(())
}

fn tagged_return(b: &MirBlock, value: ValueId, tag: i64) -> bool {
    matches!(b.insts.as_slice(),[Const{dest,c:MirConst::I64(n)}] if *n==tag
        && matches!(&b.term,Some(Terminator::Return{lo:Some(lo), hi:Some(hi),more}) if *lo==value && hi==dest && more.is_empty()))
}

// Preserve the standard library's result convention: the same CAS produces
// both the full old word and its tag. Never issue a second load to test it.
fn atomic_method(
    bodies: &[NativeBody],
    target: Label,
    arity: usize,
    tagged: bool,
) -> Option<AtomicWord> {
    let f = &bodies.iter().find(|b| b.entry == Some(target))?.mir;
    let [receiver, params @ ..] = f.params.as_slice() else {
        return None;
    };
    if f.entry.index() != 0
        || f.cleanup.is_some()
        || f.params.len() != arity
        || !f.ret_more_tys.is_empty()
        || f.ret_ty != Some(MirTy::I64)
        || f.ret_hi_ty != tagged.then_some(MirTy::I64)
        || f.ty(*receiver) != MirTy::HeapRef
        || params.iter().any(|v| f.ty(*v) != MirTy::I64)
    {
        return None;
    }
    let [entry, blocks @ ..] = f.blocks.as_slice() else {
        return None;
    };
    let [
        ProductLoad {
            dest: cell,
            object,
            slot: 0,
        },
        HostInvoke {
            dest: seen,
            dest_hi: None,
            native_id,
            layout: 0,
            args,
        },
        tail @ ..,
    ] = entry.insts.as_slice()
    else {
        return None;
    };
    let op = AtomicWord::decode(*native_id, arity)?;
    if object != receiver
        || args.first() != Some(cell)
        || args[1..] != *params
        || tagged != (op == AtomicWord::Cas)
    {
        return None;
    }
    let valid = match (op, blocks, tail) {
        (
            AtomicWord::Store,
            [],
            [
                Const {
                    dest,
                    c: MirConst::I64(0),
                },
            ],
        ) => returns(entry, *dest),
        (
            AtomicWord::Cas,
            [ok, err],
            [
                Cmp {
                    dest,
                    op: MirCmpOp::Eq,
                    ty: MirTy::I64,
                    lhs,
                    rhs,
                },
            ],
        ) => {
            lhs == seen
                && *rhs == params[0]
                && matches!(entry.term,Some(Terminator::Br{cond,taken,not_taken}) if cond==*dest && taken==ok.id && not_taken==err.id)
                && tagged_return(ok, *seen, 0)
                && tagged_return(err, *seen, 1)
        }
        (AtomicWord::Load | AtomicWord::Swap | AtomicWord::Add, [], []) => returns(entry, *seen),
        _ => false,
    };
    valid.then_some(op)
}

impl Buffers {
    // Return the SSA destinations of synthesized operations. The ordinary
    // FFI validator still rejects source-level calls to all reserved names.
    pub(super) fn lower_atomics(
        &self,
        f: &mut MirFunc,
        bodies: &[NativeBody],
    ) -> Option<BTreeSet<ValueId>> {
        let mut calls = BTreeSet::new();
        if self.atomics.is_empty() {
            return Some(calls);
        }
        let mut refs = BTreeSet::new();
        for i in f.blocks.iter().flat_map(|b| &b.insts) {
            match i {
                LoadStatic { dest, slot }
                    if self.atomics.contains(slot) && f.ty(*dest) == MirTy::HeapRef =>
                {
                    refs.insert(*dest);
                }
                StoreStatic { slot, .. } | LoadStatic { slot, .. }
                    if self.atomics.contains(slot) =>
                {
                    return None;
                }
                _ => (),
            }
        }
        if refs.is_empty() {
            return Some(calls);
        }
        for b in &mut f.blocks {
            if b.term.as_ref()?.uses().any(|v| refs.contains(&v)) {
                return None;
            }
            for i in std::mem::take(&mut b.insts) {
                match &i {
                    LoadStatic { dest, slot } if refs.contains(dest) => {
                        let key = ValueId(f.types.len() as u32);
                        f.types.push(MirTy::I64);
                        b.insts.push(Const {
                            dest: key,
                            c: MirConst::I64(i64::from(*slot)),
                        });
                        f.types[dest.index()] = MirTy::I64;
                        b.insts.push(direct(*dest, "rf_atomic_address", &[key]));
                        calls.insert(*dest);
                    }
                    Call {
                        dest,
                        target,
                        args,
                        dest_hi,
                        dest_more,
                    } if args.first().is_some_and(|v| refs.contains(v)) => {
                        if !dest_more.is_empty()
                            || f.types[dest.index()] != MirTy::I64
                            || args[1..]
                                .iter()
                                .any(|v| refs.contains(v) || f.types[v.index()] != MirTy::I64)
                        {
                            return None;
                        }
                        let op = atomic_method(bodies, *target, args.len(), dest_hi.is_some())?;
                        b.insts.push(direct(*dest, op.symbol(), args));
                        calls.insert(*dest);
                        if let Some(hi) = dest_hi {
                            if f.types[hi.index()] != MirTy::I64 {
                                return None;
                            }
                            let tag = ValueId(f.types.len() as u32);
                            f.types.push(MirTy::Bool);
                            b.insts.push(Cmp {
                                dest: tag,
                                op: MirCmpOp::Ne,
                                ty: MirTy::I64,
                                lhs: *dest,
                                rhs: args[1],
                            });
                            b.insts.push(Cast {
                                dest: *hi,
                                src: tag,
                                kind: MirCastKind::Word,
                                to: MirTy::I64,
                            });
                        }
                    }
                    _ if i.operands().iter().any(|v| refs.contains(v)) => return None,
                    _ => b.insts.push(i),
                }
            }
        }
        Some(calls)
    }
}

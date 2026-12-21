//! Resolve the compiler's closed finalizer registry at package time. Only
//! nonescaping, single scalar owners can be replaced by their field. A
//! release calls the original Coil drop body, never a host callback.
use super::*;
use MirInst::*;
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Registry(BTreeMap<u32, (u32, Option<Label>)>);

impl Registry {
    pub fn decode(setup: &MirFunc, bodies: &[NativeBody]) -> Option<Self> {
        let [b] = setup.blocks.as_slice() else {
            return None;
        };
        let [
            rows @ ..,
            Const {
                dest: zero,
                c: MirConst::I64(0),
            },
        ] = b.insts.as_slice()
        else {
            return None;
        };
        if !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==zero && more.is_empty())
            || setup.cleanup.is_some()
            || !setup.params.is_empty()
        {
            return None;
        }
        let mut entries = BTreeMap::new();
        let flags = common::EARLY_DROP_FLAG | common::CYCLIC_TYPE_FLAG | common::IDENTITY_TYPE_FLAG;
        for row in rows.chunks(3) {
            let [
                Const {
                    dest: key,
                    c: MirConst::I64(raw),
                },
                callback,
                HostInvoke {
                    native_id,
                    dest_hi: None,
                    layout: 0,
                    args,
                    ..
                },
            ] = row
            else {
                return None;
            };
            let (value, label) = match callback {
                CodePtr { dest, target }
                    if bodies
                        .iter()
                        .any(|b| b.entry == Some(*target) && b.name.ends_with("::drop")) =>
                {
                    (*dest, Some(*target))
                }
                Const {
                    dest,
                    c: MirConst::I64(0),
                } => (*dest, None),
                _ => return None,
            };
            let raw = u32::try_from(*raw).ok()?;
            let id = raw & !flags;
            if *native_id as usize != common::host_native_id("gc_register_finalizer")?
                || args.as_slice() != [*key, value]
                || id == 0
                || entries.insert(id, (raw & flags, label)).is_some()
            {
                return None;
            }
        }
        Some(Self(entries))
    }

    pub(super) fn has_drop(&self, id: u32) -> bool {
        self.0.get(&id).is_some_and(|(_, label)| label.is_some())
    }

    pub(super) fn drop_label(&self, id: u32) -> Option<Label> {
        self.0.get(&id)?.1
    }
    fn target(&self, id: u32) -> Option<Label> {
        match self.0.get(&id)? {
            (common::EARLY_DROP_FLAG, Some(label)) => Some(*label),
            _ => None,
        }
    }

    // Scalar replacement preserves the receiver only for field reads.
    // The receiver is borrowed and its keepalive cannot itself run drop.
    pub(super) fn receiver(&self, target: Label, f: &mut MirFunc) -> Option<()> {
        if !self.0.values().any(|(_, l)| *l == Some(target)) {
            return Some(());
        }
        let [v] = f.params.as_slice() else {
            return None;
        };
        if f.types[v.index()] != MirTy::HeapRef || f.ret_ty != Some(MirTy::I64) {
            return None;
        }
        // A private receiver can be cleared on release. Prove the new
        // field is dead on every successor, including loop back edges.
        let mut pending = Vec::new();
        for b in &f.blocks {
            let mut written = false;
            for i in &b.insts {
                match i {
                    HeapFieldStore { object, .. } if object == v => written = true,
                    ProductLoad { object, .. } if object == v && written => return None,
                    _ => (),
                }
            }
            if written {
                pending.extend(b.term.as_ref()?.successors());
            }
        }
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let b = &f.blocks[id.index()];
            if b.insts
                .iter()
                .any(|i| matches!(i,ProductLoad{object,..} if object==v))
            {
                return None;
            }
            pending.extend(b.term.as_ref()?.successors());
        }
        for b in &mut f.blocks {
            for i in &mut b.insts {
                match i {
                    ProductLoad {
                        object,
                        dest,
                        slot: 0,
                    } if object == v && f.types[dest.index()] == MirTy::I64 => *i = copy(*dest, *v),
                    HeapFieldStore {
                        object,
                        dest,
                        index: 0,
                        scalar: true,
                        owned: None,
                        value,
                    } if object == v && f.types[value.index()] == MirTy::I64 => {
                        *i = copy(*dest, *value)
                    }
                    KeepAlive { value, dest } if value == v => {
                        *i = Const {
                            dest: *dest,
                            c: MirConst::Bool(false),
                        }
                    }
                    _ if i.operands().contains(v) => return None,
                    _ => (),
                }
            }
            if b.term.as_ref()?.uses().any(|x| x == *v) {
                return None;
            }
        }
        f.types[v.index()] = MirTy::I64;
        Some(())
    }

    pub(super) fn lower(&self, f: &mut MirFunc, scalar_result: bool) -> Option<bool> {
        let mut owners = BTreeMap::new();
        for b in &f.blocks {
            for (n, i) in b.insts.iter().enumerate() {
                if let Alloc {
                    kind:
                        MirAllocKind::Object {
                            type_id,
                            nfields: 1,
                        },
                    dest,
                    elems,
                    ..
                } = i
                {
                    // A returned scalar record has no destructor. Leave its
                    // exact constructor and return edge for the result verifier.
                    if scalar_result && !self.has_drop(*type_id) {
                        continue;
                    }
                    let [
                        GcBarrier {
                            object,
                            dest: owner,
                            kind: MirGcKind::Safepoint,
                        },
                        HeapFieldStore {
                            object: base,
                            index: 0,
                            scalar: true,
                            owned: None,
                            value,
                            ..
                        },
                        ..,
                    ] = &b.insts[n + 1..]
                    else {
                        return None;
                    };
                    if !elems.is_empty()
                        || object != dest
                        || owner != base
                        || f.types[value.index()] != MirTy::I64
                    {
                        return None;
                    }
                    owners.insert(*owner, self.target(*type_id)?);
                }
            }
        }
        if owners.is_empty() {
            return Some(false);
        }
        // Each owner is born at initialization. Every incoming edge must
        // agree and each return must have consumed it. Never hoist a drop
        // across a branch or synthesize teardown for an escaping object.
        let mut incoming = vec![None; f.blocks.len()];
        incoming[f.entry.index()] = Some(BTreeSet::new());
        let mut todo = vec![f.entry];
        while let Some(id) = todo.pop() {
            let mut live = incoming[id.index()].clone()?;
            let b = &mut f.blocks[id.index()];
            let old = std::mem::take(&mut b.insts);
            let mut seq = &old[..];
            while let Some((i, rest)) = seq.split_first() {
                if let [
                    Alloc {
                        kind: MirAllocKind::Object { nfields: 1, .. },
                        ..
                    },
                    GcBarrier { dest, .. },
                    HeapFieldStore { value, .. },
                    tail @ ..,
                ] = seq
                    && owners.contains_key(dest)
                {
                    if !live.insert(*dest) {
                        return None;
                    }
                    f.types[dest.index()] = MirTy::I64;
                    b.insts.push(copy(*dest, *value));
                    seq = tail;
                    continue;
                }
                match i {
                    ProductLoad {
                        object,
                        dest,
                        slot: 0,
                    } if live.contains(object) && f.types[dest.index()] == MirTy::I64 => {
                        b.insts.push(copy(*dest, *object))
                    }
                    KeepAlive { value, dest } if live.remove(value) => {
                        f.types[dest.index()] = MirTy::I64;
                        b.insts.push(Call {
                            target: owners[value],
                            args: vec![*value],
                            dest: *dest,
                            dest_hi: None,
                            dest_more: vec![],
                        });
                    }
                    _ if i.operands().iter().any(|v| owners.contains_key(v)) => return None,
                    _ => b.insts.push(i.clone()),
                }
                seq = rest;
            }
            let term = b.term.as_ref()?;
            if term.uses().any(|v| owners.contains_key(&v))
                || (matches!(term, Terminator::Return { .. }) && !live.is_empty())
            {
                return None;
            }
            for next in term.successors() {
                if next.index() <= id.index() && !live.is_empty() {
                    return None;
                }
                match &incoming[next.index()] {
                    Some(prior) if prior != &live => return None,
                    Some(_) => (),
                    None => {
                        incoming[next.index()] = Some(live.clone());
                        todo.push(next);
                    }
                }
            }
        }
        Some(true)
    }
}

pub(super) fn copy(dest: ValueId, v: ValueId) -> MirInst {
    Bin {
        dest,
        op: MirBinOp::BitOr,
        ty: MirTy::I64,
        lhs: v,
        rhs: v,
    }
}

// No unwind support yet. Check the entire reachable graph of an owning
// frame, including drop bodies, after specialization. C imports must
// obey the ordinary non-unwinding C ABI.
pub(super) fn no_unwind(f: &MirFunc, fallible: &BTreeSet<u32>) -> bool {
    f.blocks.iter().flat_map(|b| &b.insts).all(|i| match i {
        Call { target, .. } => !fallible.contains(&target.0),
        ExternCall { sig, .. } => {
            !sig.symbol.starts_with("rf_") && !sig.symbol.starts_with("coil_bootstrap_")
                || matches!(
                    sig.symbol.as_str(),
                    "rf_literal"
                        | "rf_equal"
                        | "rf_get_word"
                        | "rf_set_word"
                        | "rf_compare"
                        | "coil_bootstrap_rf_output"
                        | "coil_bootstrap_rf_drop"
                        | "strlen"
                )
        }
        Bin {
            ty: MirTy::F64,
            op: MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul | MirBinOp::Div,
            ..
        } => true,
        Bin {
            op: MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul | MirBinOp::Div,
            ..
        } => false,
        _ => true,
    })
}

// For a non-unwinding body the ordinary MIR already runs each defer on
// all normal exits. Only the exceptional pad needs its armed bits.
pub(super) fn normal_edges(f: &mut MirFunc) -> Option<bool> {
    if f.cleanup.is_none() {
        return Some(false);
    }
    let mut has_flags = false;
    for i in f.blocks.iter().flat_map(|b| &b.insts) {
        match i {
            HomeStore { value, .. } if f.types[value.index()] == MirTy::Bool => {
                has_flags = true;
            }
            HomeStore { .. } | HomeLoad { .. } | ExternCall { .. } | Panic { .. } => return None,
            _ => (),
        }
    }
    if !has_flags {
        return None;
    }
    for b in &mut f.blocks {
        b.insts.retain(|i| !matches!(i, HomeStore { .. }));
    }
    f.cleanup = None;
    f.verify().ok()?;
    Some(true)
}

// A positive proof for normal-only defer. This is separate from the
// destructor check: unknown foreign calls and recursion are not eligible.
// Fatal allocator failure aborts the program, it never unwinds a Coil pad.
pub(super) fn ordinary(f: &MirFunc, verified: &BTreeSet<u32>) -> bool {
    for block in &f.blocks {
        if !matches!(
            block.term,
            Some(Terminator::Br { .. } | Terminator::Jump { .. } | Terminator::Return { .. })
        ) {
            return false;
        }
        for inst in &block.insts {
            let safe = match inst {
                Const { .. }
                | Cmp { .. }
                | Phi { .. }
                | KeepAlive { .. }
                | Unary {
                    op: MirUnaryOp::Not,
                    ..
                }
                | Bin {
                    op: MirBinOp::BitAnd | MirBinOp::BitOr,
                    ..
                } => true,
                Call { target, .. } => verified.contains(&target.0),
                // A checked integer error ends the process through rf_exit
                // with status 1, like allocator failure: it never unwinds a
                // Coil pad, so it cannot skip a defer that would have run.
                Bin {
                    op: MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul,
                    ty: MirTy::I64,
                    ..
                } => true,
                // write_from returns at most length-offset (or a small negative status).
                Bin {
                    op: MirBinOp::Add,
                    lhs,
                    rhs,
                    ..
                } => matches!(f.def_of(*rhs),
                    Some((_,ExternCall{sig,args,..})) if sig.symbol=="rf_write_from" && args.last()==Some(lhs)),
                ExternCall { sig, .. } => matches!(
                    sig.symbol.as_str(),
                    "rf_literal"
                        | "strlen"
                        | "rf_record"
                        | "rf_open_view"
                        | "rf_close_view"
                        | "rf_copy_view"
                        | "rf_publish"
                        | "rf_items"
                        | "rf_view_length"
                        | "rf_wait_output"
                        | "rf_write_from"
                        | "rf_write_failed"
                        | "coil_bootstrap_rf_append"
                        | "coil_bootstrap_rf_output"
                        | "coil_bootstrap_rf_drop"
                ),
                _ => false,
            };
            if !safe {
                return false;
            }
        }
    }
    true
}

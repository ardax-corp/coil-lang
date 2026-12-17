//! In-memory WAIT transport. Neither the section writer nor any loader
//! accepts this evidence. The issuer keeps the fresh compiler witnesses
//! separate from the proposed directory, which is never authoritative.

use sha2::{Digest, Sha256};

use super::{HashMap, Label, MirAllocKind, MirCastKind, MirConst, MirFunc, MirGcKind, MirInst, MirTy, NativeBody, Terminator, ValueId};
use crate::mir::func::WaitOwners;

/// Semantic versions only. Wire discriminants require archive coordination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Manifest {
    Direct {
        /// Detect stale pairing. A digest is not a trust credential.
        section_digest: [u8; 32],
        records: Vec<Direct>,
    },
    Unsupported,
}

/// One task entry with one owner. Block zero is the only supported block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Direct {
    pub ordinal: usize,
    pub entry: Label,
    pub pc: u32,
    pub op: usize,
    pub site: ValueId,
    pub owner: ValueId,
    pub home: u16,
}

/// The compiler's section and retained witnesses. No constructor from
/// external bytes. A future persisted reader needs equivalent evidence
/// for the scalar and task-entry facts erased by lowering.
pub struct Capture<'a> {
    section: Vec<u8>,
    witnesses: Vec<(usize, &'a WaitOwners)>,
}

impl<'a> Capture<'a> {
    /// Issue only for exact, already certified compiler bodies.
    pub fn issue(bodies: &'a [NativeBody], ids: &HashMap<String, u32>) -> (Self, Option<Manifest>) {
        let mut records = Vec::new();
        let mut witnesses = Vec::new();
        for (ordinal, body) in bodies.iter().enumerate() {
            if let Some(proof) = body.mir.wait_owners.as_deref()
                && let Some(record) = derive(bodies, ids, ordinal, proof)
            {
                records.push(record);
                witnesses.push((ordinal, proof));
            }
        }
        let section = super::encode(bodies, ids, &[]);
        let manifest = (!records.is_empty()).then(|| Manifest::Direct {
            section_digest: Sha256::digest(&section).into(),
            records,
        });
        (Self { section, witnesses }, manifest)
    }

    /// Decode the immutable section afresh. Reconstruct every record before
    /// attaching any proof. Even one mismatch leaves the entire set opaque.
    pub fn decode(&self, manifest: Option<&Manifest>) -> Result<Vec<NativeBody>, String> {
        let (mut bodies, ids) = super::decode(&self.section)?;
        let Some(Manifest::Direct { section_digest, records }) = manifest else { return Ok(bodies) };
        if records.len() != self.witnesses.len() || Sha256::digest(&self.section)[..] != section_digest[..]
            || !self.witnesses.iter().zip(records).all(|(&(i, proof), claim)| {
                derive(&bodies, &ids, i, proof).as_ref() == Some(claim)
            })
        {
            return Ok(bodies);
        }
        for &(ordinal, proof) in &self.witnesses {
            bodies[ordinal].mir.wait_owners = Some(Box::new(proof.clone()));
        }
        Ok(bodies)
    }
}

fn derive(bodies: &[NativeBody], ids: &HashMap<String, u32>, ordinal: usize, proof: &WaitOwners) -> Option<Direct> {
    let body = bodies.get(ordinal)?;
    let entry = body.entry?;
    let pc = *ids.get(&body.name)?;
    let f = &body.mir;
    let [(owner, home)] = *proof.slots.as_slice() else { return None };
    let [key] = *f.params.as_slice() else { return None };
    let [block] = f.blocks.as_slice() else { return None };
    if !proof.task_entry || f.name != body.name || pc == super::NO_PC
        || bodies.iter().enumerate().any(|(i, b)| i != ordinal && (b.entry == Some(entry) || ids.get(&b.name) == Some(&pc)))
        || !condition_entry(bodies, entry) || f.opaque_words || f.home_base.is_some()
        || f.homes != [MirTy::I64; 2] || !f.region_allocs.is_empty() || f.emit_refusal.is_some()
        || f.types.get(key.index()) != Some(&MirTy::I64) || f.types.get(owner.index()) != Some(&MirTy::HeapRef)
        || f.types.get(proof.site.index()) != Some(&MirTy::I64)
        || f.verify().is_err() || f.verify_dominance().is_err()
    {
        return None;
    }
    let op = block.insts.iter().position(|i| i.dest() == proof.site)?;
    let (prefix, rest) = block.insts.split_at(op);
    let (wait, after) = rest.split_first()?;
    if !matches!(wait, MirInst::HostInvoke { native_id: common::TASK_COND_WAIT_ID, dest_hi: None, layout: 0, args, .. }
        if args.as_slice() == [key])
    {
        return None;
    }
    let alias = construction(prefix, owner, home)?;
    if !exits(f, after, owner, alias, home) {
        return None;
    }
    Some(Direct { ordinal, entry, pc, op, site: proof.site, owner, home })
}

/// Require positive evidence of coroutine construction with a scalar key.
/// An arbitrary I64 parameter alone does not establish its ownership.
fn condition_entry(bodies: &[NativeBody], entry: Label) -> bool {
    let mut found = false;
    for (caller, block) in bodies.iter().flat_map(|b| b.mir.blocks.iter().map(|block| (&b.mir, block))) {
        for (i, inst) in block.insts.iter().enumerate() {
            if let MirInst::Alloc { kind: MirAllocKind::Coro { target }, elems, .. } = inst
                && *target == entry
            {
                let [key] = elems.as_slice() else { return false };
                if caller.verify().is_err() || caller.verify_dominance().is_err()
                    || caller.types.get(key.index()) != Some(&MirTy::I64)
                    || !block.insts[..i].iter().any(|inst| matches!(inst,
                        MirInst::HostInvoke { native_id: common::TASK_COND_NEW_ID, dest, dest_hi: None, args, .. }
                        if dest == key && args.is_empty()))
                {
                    return false;
                }
                found = true;
            }
        }
    }
    found
}

/// Replay a fresh allocation's count acquisition and stable home. The
/// safepoint alias is present in raw MIR and folded in optimized MIR.
fn acquire(insts: &[MirInst], owner: ValueId, home: u16) -> Option<(ValueId, &[MirInst])> {
    use MirInst::*;
    let (alias, rest) = match insts {
        [GcBarrier { dest, kind: MirGcKind::Safepoint, object }, rest @ ..] if *object == owner => (*dest, rest),
        _ => (owner, insts),
    };
    let [RcInc { src, guard: None, .. }, Cast { dest, kind: MirCastKind::Word, to: MirTy::I64, src: cast },
        HomeStore { home: h, value, .. }, tail @ ..] = rest else { return None };
    (*src == owner && *cast == owner && *h == home && value == dest).then_some((alias, tail))
}

fn construction(prefix: &[MirInst], owner: ValueId, home: u16) -> Option<ValueId> {
    use MirInst::*;
    let [Const { dest: scalar, c: MirConst::I64(_) },
        Alloc { dest, kind: MirAllocKind::Object { nfields: 1, .. }, elems, .. }, rest @ ..] = prefix else { return None };
    if *dest != owner || !elems.is_empty() || home != 0 {
        return None;
    }
    let (alias, rest) = acquire(rest, owner, home)?;
    matches!(rest, [HeapFieldStore { object, value, index: 0, scalar: true, owned: None, .. }]
        if *object == alias && value == scalar).then_some(alias)
}

/// Read the scalar field, publish its value and construct the scalar
/// coroutine result. The result owns a different home only after the wait.
fn exits(f: &MirFunc, after: &[MirInst], owner: ValueId, alias: ValueId, home: u16) -> bool {
    use MirInst::*;
    let [ProductLoad { dest: field, object, slot: 0 }, StoreStatic { value, .. },
        Const { dest: scalar, c: MirConst::I64(_) },
        Alloc { dest: result, kind: MirAllocKind::Enum { .. }, elems, .. }, rest @ ..] = after else { return false };
    let Some((returned, tail)) = acquire(rest, *result, 1) else { return false };
    if *object != alias || field != value || elems.as_slice() != [*scalar]
        || f.types.get(field.index()) != Some(&MirTy::I64) || f.types.get(result.index()) != Some(&MirTy::HeapRef)
        || !matches!(&f.blocks[0].term, Some(Terminator::Return { lo: Some(v), hi: None, more }) if *v == returned && more.is_empty())
        || !matches!(tail, [KeepAlive { value, .. }, Const { dest: zero, c: MirConst::I64(0) },
            HomeStore { home: h, value: clear, .. }, RcDec { src, guard: None, .. }]
            if *value == alias && *h == home && clear == zero && *src == owner)
    {
        return false;
    }
    let Some(pad) = f.cleanup.as_deref() else { return false };
    let [block] = pad.blocks.as_slice() else { return false };
    pad.cleanup.is_none() && pad.homes == f.homes && pad.params.is_empty() && pad.home_base.is_none()
        && pad.verify().is_ok() && pad.verify_dominance().is_ok()
        && matches!(block.insts.as_slice(), [
            HomeLoad { home: h, dest: a }, RcDec { src: x, guard: None, .. },
            HomeLoad { home: 1, dest: b }, RcDec { src: y, guard: None, .. },
            HostInvoke { native_id: common::UNWIND_RESUME_ID, dest_hi: None, args, .. },
            Const { dest: zero, c: MirConst::I64(0) }]
            if *h == home && a == x && b == y && args.is_empty()
            && matches!(&block.term, Some(Terminator::Return { lo: Some(v), hi: None, more }) if v == zero && more.is_empty()))
}

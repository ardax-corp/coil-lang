//! In-memory WAIT transport. Neither the section writer nor any loader
//! accepts this evidence. Issuance requires fresh compiler evidence, but
//! verification has access only to a decoded program and a proposed manifest.

pub mod experimental;
#[cfg(all(test, not(target_family = "wasm")))]
mod closed;

use std::collections::HashSet;

use common::{ArchivedProgram, StartupOp, WORD_SCALAR};
use sha2::{Digest, Sha256};

use super::{HashMap, Label, MirAllocKind, MirCastKind, MirConst, MirFunc, MirGcKind, MirInst, MirLayout, MirTy, NativeBody, Terminator, ValueId};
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

// The harness selects the direct schema out of band. No archive magic,
// format number, padding or machine-sized fields are part of this payload.
const CHECKSUM: usize = 32;
const ROW: usize = 6 * size_of::<u32>() + size_of::<u16>();

fn checksum(section_digest: &[u8; 32], rows: &[u8]) -> [u8; CHECKSUM] {
    Sha256::new().chain_update(section_digest).chain_update(rows).finalize().into()
}

impl Manifest {
    /// Encode a separate optional payload, never appended to legacy MIR.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let Self::Direct { section_digest, records } = self else { return None };
        if records.is_empty() {
            return None;
        }
        let mut bytes = Vec::with_capacity(records.len().checked_mul(ROW)?.checked_add(CHECKSUM)?);
        bytes.resize(CHECKSUM, 0);
        for r in records {
            for word in [u32::try_from(r.ordinal).ok()?, r.entry.0, r.pc, u32::try_from(r.op).ok()?, r.site.0, r.owner.0] {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
            bytes.extend_from_slice(&r.home.to_le_bytes());
        }
        let (digest, rows) = bytes.split_at_mut(CHECKSUM);
        digest.copy_from_slice(&checksum(section_digest, rows));
        Some(bytes)
    }

    /// Only called on the direct channel of a verified capture. Bound the
    /// decoded count by the exact section before hashing or allocating.
    fn decode_direct(bytes: &[u8], program: &VerifiedProgram) -> Option<Vec<Direct>> {
        let (stored, payload) = bytes.split_first_chunk::<CHECKSUM>()?;
        let (rows, extra) = payload.as_chunks::<ROW>();
        if rows.is_empty() || rows.len() > program.bodies.len() || !extra.is_empty() {
            return None;
        }
        let section = Sha256::digest(&program.program.native_mir);
        if *stored != checksum(&section.into(), payload) {
            return None;
        }
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            let (words, home) = row.split_at(ROW - size_of::<u16>());
            let [ordinal, entry, pc, op, site, owner] = words.as_chunks::<4>().0 else { return None };
            let ordinal = usize::try_from(u32::from_le_bytes(*ordinal)).ok()?;
            if ordinal >= program.bodies.len() || records.last().is_some_and(|prev: &Direct| prev.ordinal >= ordinal) {
                return None;
            }
            records.push(Direct {
                ordinal,
                entry: Label(u32::from_le_bytes(*entry)),
                pc: u32::from_le_bytes(*pc),
                op: usize::try_from(u32::from_le_bytes(*op)).ok()?,
                site: ValueId(u32::from_le_bytes(*site)),
                owner: ValueId(u32::from_le_bytes(*owner)),
                home: u16::from_le_bytes(home.try_into().ok()?),
            });
        }
        Some(records)
    }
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

/// An in-memory channel for a freshly issued directory. No public
/// constructor from archive bytes alone. No reference to the compiler.
pub struct Capture {
    verified: VerifiedProgram,
}

/// Only for the compiler round trip. The input must match a fresh capture
/// before we use the ordinary MIR reader and compiler verification passes.
/// This does not establish a loader for untrusted external MIR.
struct VerifiedProgram {
    program: ArchivedProgram,
    bodies: Vec<NativeBody>,
    ids: HashMap<String, u32>,
}

impl VerifiedProgram {
    fn from_capture(source: &[NativeBody], source_ids: &HashMap<String, u32>, bytes: &[u8]) -> Option<Self> {
        let program = common::decode_archived_program(bytes).ok()?;
        let section = &program.native_mir;
        if super::encode(source, source_ids, &common::section_inline_scopes(section)) != *section {
            return None;
        }
        let verified = Self::verify(program)?;
        (verified.ids == *source_ids).then_some(verified)
    }

    // Only after fresh section comparison or whole-envelope receipt validation.
    fn verify(program: ArchivedProgram) -> Option<Self> {
        let section = &program.native_mir;
        if program.version != common::ARCHIVE_VERSION || program.memory != common::MemoryStrategy::Counting.code()
            || !program.exports.is_empty() || program.static_word_kinds.len() != program.static_slot_count as usize
        {
            return None;
        }
        let (bodies, ids) = super::decode(section).ok()?;
        let mut labels = HashSet::new();
        let mut names = HashSet::new();
        // Link names are unique. Initializers and test wrappers have
        // independent MIR display names, which do not identify entries.
        for body in &bodies {
            if !names.insert(&body.name) || !labels.insert(body.entry?.0) {
                return None;
            }
        }
        // Helpers may have labels without public entry ids. The visible
        // entry map must nevertheless close over all startup and main calls.
        let mut pcs = HashSet::new();
        if program.fn_symbols.len() != ids.len() || !program.fn_symbols.iter().all(|s| {
            ids.get(&s.name) == Some(&s.body_id) && pcs.insert(s.body_id)
        }) || program.main.is_some_and(|pc| !pcs.contains(&pc)) {
            return None;
        }
        for op in &program.startup {
            let ok = match *op {
                StartupOp::Call { entry } => pcs.contains(&entry),
                StartupOp::Init { entry, slot } => pcs.contains(&entry) && slot < program.static_slot_count,
                StartupOp::Restore { at } => {
                    let snapshot = common::HeapSnapshot::decode(program.constants.get(at as usize..)?).ok()?;
                    snapshot.statics.iter().all(|(slot, _)| *slot < program.static_slot_count)
                }
            };
            if !ok {
                return None;
            }
        }
        for body in &bodies {
            if !body.mir.unbound_code_targets(&labels).is_empty() {
                return None;
            }
            let mut frame = Some(&body.mir);
            while let Some(f) = frame {
                if f.emit_refusal.is_some() || f.wait_owners.is_some() {
                    return None;
                }
                f.verify().ok()?;
                f.verify_dominance().ok()?;
                frame = f.cleanup.as_deref();
            }
        }
        Some(Self { program, bodies, ids })
    }

    fn records(&self) -> Vec<Direct> {
        (0..self.bodies.len()).filter_map(|i| derive(&self.bodies, &self.ids, &self.program, i)).collect()
    }
}

impl Capture {
    /// Verify the complete round trip before deriving any WAIT facts.
    /// Fresh ownership insertion must independently agree at issuance.
    pub fn issue(source: &[NativeBody], ids: &HashMap<String, u32>, bytes: &[u8]) -> Option<(Self, Manifest)> {
        let verified = VerifiedProgram::from_capture(source, ids, bytes)?;
        let records = verified.records();
        if records.is_empty() || records.iter().any(|r| {
            source[r.ordinal].mir.wait_owners.as_deref() != Some(&r.proof())
        }) {
            return None;
        }
        let section_digest = Sha256::digest(&verified.program.native_mir).into();
        Some((Self { verified }, Manifest::Direct { section_digest, records }))
    }

    /// Never mutate the verified input. A second admission without evidence
    /// must remain opaque even after a successful first admission.
    pub fn admit(&self, payload: Option<&[u8]>) -> Vec<NativeBody> {
        let mut bodies = self.verified.bodies.clone();
        if let Some(records) = payload.and_then(|p| self.verified.check_records(p)) {
            install(&mut bodies, records);
        }
        bodies
    }
}

impl VerifiedProgram {
    fn check_records(&self, payload: &[u8]) -> Option<Vec<Direct>> {
        let claims = Manifest::decode_direct(payload, self)?;
        let records = self.records();
        (records == claims).then_some(records)
    }
}

fn install(bodies: &mut [NativeBody], records: Vec<Direct>) {
    for record in records {
        bodies[record.ordinal].mir.wait_owners = Some(Box::new(record.proof()));
    }
}

impl Direct {
    fn proof(&self) -> WaitOwners {
        WaitOwners { task_entry: true, site: self.site, slots: vec![(self.owner, self.home)] }
    }
}

fn derive(bodies: &[NativeBody], ids: &HashMap<String, u32>, program: &ArchivedProgram, ordinal: usize) -> Option<Direct> {
    let body = &bodies[ordinal];
    let entry = body.entry?;
    let pc = *ids.get(&body.name)?;
    let f = &body.mir;
    let [key] = *f.params.as_slice() else { return None };
    let [block] = f.blocks.as_slice() else { return None };
    if f.name != body.name || pc == super::NO_PC || f.opaque_words || f.home_base.is_some()
        || f.homes != [MirTy::I64; 2] || !f.region_allocs.is_empty() || f.emit_refusal.is_some()
        || f.ret_ty != Some(MirTy::HeapRef) || f.ret_hi_ty.is_some() || !f.ret_more_tys.is_empty()
        || f.ret_layout != MirLayout::Word || f.types.get(key.index()) != Some(&MirTy::I64)
    {
        return None;
    }
    let op = block.insts.iter().position(|i| matches!(i, MirInst::HostInvoke { native_id: common::TASK_COND_WAIT_ID, .. }))?;
    let (prefix, rest) = block.insts.split_at(op);
    let (wait, after) = rest.split_first()?;
    let MirInst::HostInvoke { dest: site, dest_hi: None, layout: 0, args, .. } = wait else { return None };
    let site = *site;
    if args.as_slice() != [key] || f.types.get(site.index()) != Some(&MirTy::I64)
    {
        return None;
    }
    let (owner, alias, home) = construction(program, prefix)?;
    if f.types.get(owner.index()) != Some(&MirTy::HeapRef) || f.types.get(alias.index()) != Some(&MirTy::HeapRef)
        || !exits(program, f, after, owner, alias, home)
        || program.main == Some(pc) || program.startup.iter().any(|op| matches!(op,
            common::StartupOp::Call { entry } | common::StartupOp::Init { entry, .. } if *entry == pc))
        || !condition_entry(bodies, entry)
    {
        return None;
    }
    Some(Direct { ordinal, entry, pc, op, site, owner, home })
}

/// Every reference to this label must construct the same one-key task.
/// Count direct calls, function values, cleanup and twin references too.
fn condition_entry(bodies: &[NativeBody], entry: Label) -> bool {
    let mut constructors = 0;
    let mut references = 0;
    for body in bodies {
        let caller = &body.mir;
        // code_targets follows ordinary allocations and cleanup pads.
        // A reuse allocation is outside that enumeration.
        let mut frame = Some(caller);
        while let Some(f) = frame {
            if f.tail_targets.contains(&entry) || f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i,
                MirInst::AllocAt { kind: MirAllocKind::Coro { target } | MirAllocKind::Fn { target, .. }
                    | MirAllocKind::PolyFn { target } | MirAllocKind::PolyFnCapture { target, .. }, .. }
                    if *target == entry))
            {
                return false;
            }
            frame = f.cleanup.as_deref();
        }
        references += caller.code_targets().into_iter().filter(|l| *l == entry).count();
        for block in &caller.blocks {
            for (i, inst) in block.insts.iter().enumerate() {
                if let MirInst::Alloc { kind: MirAllocKind::Coro { target }, dest, elems, .. } = inst
                    && *target == entry
                {
                    let [key] = elems.as_slice() else { return false };
                    if caller.opaque_words
                        || caller.types.get(dest.index()) != Some(&MirTy::HeapRef)
                        || caller.types.get(key.index()) != Some(&MirTy::I64)
                        || !block.insts[..i].iter().any(|inst| matches!(inst,
                            MirInst::HostInvoke { native_id: common::TASK_COND_NEW_ID, dest, dest_hi: None, layout: 0, args }
                            if dest == key && args.is_empty()))
                        || !spawned(caller, &block.insts[i + 1..], *dest)
                    {
                        return false;
                    }
                    constructors += 1;
                }
            }
        }
    }
    constructors != 0 && constructors == references
}

/// The next operation after acquiring the coroutine must give it directly
/// to the scheduler. No closure, indirect call or external capture.
fn spawned(caller: &MirFunc, insts: &[MirInst], coro: ValueId) -> bool {
    use MirInst::*;
    let Some((alias, home, rest)) = acquire(insts, coro) else { return false };
    let [HostInvoke { native_id, args, dest_hi: None, layout: 0, .. }, Const { dest: zero, c: MirConst::I64(0) },
        HomeStore { home: h, value, .. }, RcDec { src, guard: None, .. }, ..] = rest else { return false };
    let [scope, task] = args.as_slice() else { return false };
    if common::host_native_id("task_spawn") != Some(usize::from(*native_id))
        || *task != alias || *src != coro || *h != home || value != zero
        || !matches!(caller.def_inst(*scope), Some(HostInvoke {
            native_id: common::TASK_SCOPE_OPEN_ID, args, dest_hi: None, layout: 0, .. } ) if args.is_empty())
    {
        return false;
    }
    // No additional use can pass the coroutine to another invocation.
    // Acquisition, word cast, spawn and release consume four reads plus
    // the raw safepoint alias if present.
    let uses = |v: &ValueId| *v == coro || *v == alias;
    let reads: usize = caller.blocks.iter().map(|b| {
        b.insts.iter().flat_map(MirInst::operands).filter(uses).count()
            + b.term.iter().flat_map(Terminator::uses).filter(uses).count()
    }).sum();
    reads == 4 + usize::from(alias != coro)
}

/// Replay a fresh allocation's count acquisition and stable home. The
/// safepoint alias is present in raw MIR and folded in optimized MIR.
fn acquire(insts: &[MirInst], owner: ValueId) -> Option<(ValueId, u16, &[MirInst])> {
    use MirInst::*;
    let (alias, rest) = match insts {
        [GcBarrier { dest, kind: MirGcKind::Safepoint, object }, rest @ ..] if *object == owner => (*dest, rest),
        _ => (owner, insts),
    };
    let [RcInc { src, guard: None, .. }, Cast { dest, kind: MirCastKind::Word, to: MirTy::I64, src: cast },
        HomeStore { home: h, value, .. }, tail @ ..] = rest else { return None };
    (*src == owner && *cast == owner && value == dest).then_some((alias, *h, tail))
}

fn construction(program: &ArchivedProgram, prefix: &[MirInst]) -> Option<(ValueId, ValueId, u16)> {
    use MirInst::*;
    let [Const { dest: scalar, c: MirConst::I64(_) },
        Alloc { dest, kind: MirAllocKind::Object { type_id, nfields: 1 }, elems, kinds }, rest @ ..] = prefix else { return None };
    let mut rows = program.class_word_kinds.iter().filter(|row| row.type_id == *type_id);
    if *type_id == 0 || rows.next()?.kinds != [WORD_SCALAR] || rows.next().is_some()
        || *kinds != u32::from(WORD_SCALAR) || !elems.is_empty()
    {
        return None;
    }
    let (alias, home, rest) = acquire(rest, *dest)?;
    matches!(rest, [HeapFieldStore { object, value, index: 0, scalar: true, owned: None, .. }]
        if *object == alias && value == scalar && home == 0).then_some((*dest, alias, home))
}

/// Read the scalar field, publish its value and construct the scalar
/// coroutine result. The result owns a different home only after the wait.
fn exits(program: &ArchivedProgram, f: &MirFunc, after: &[MirInst], owner: ValueId, alias: ValueId, home: u16) -> bool {
    use MirInst::*;
    let [ProductLoad { dest: field, object, slot: 0 }, StoreStatic { value, slot, .. },
        Const { dest: scalar, c: MirConst::I64(_) },
        Alloc { dest: result, kind: MirAllocKind::Enum { .. }, elems, kinds }, rest @ ..] = after else { return false };
    let Some((returned, 1, tail)) = acquire(rest, *result) else { return false };
    if *slot >= program.static_slot_count || program.static_word_kinds.get(*slot as usize) != Some(&WORD_SCALAR)
        || *kinds != u32::from(WORD_SCALAR) || *object != alias || field != value || elems.as_slice() != [*scalar]
        || f.types.get(field.index()) != Some(&MirTy::I64) || f.types.get(result.index()) != Some(&MirTy::HeapRef)
        || !matches!(&f.blocks[0].term, Some(Terminator::Return { lo: Some(v), hi: None, more }) if *v == returned && more.is_empty())
        || !matches!(tail, [KeepAlive { value, .. }, Const { dest: zero, c: MirConst::I64(0) },
            HomeStore { home: h, value: clear, .. }, RcDec { src, guard: None, .. }]
            if *value == alias && *h == home && clear == zero && *src == owner)
    {
        return false;
    }
    cleanup_pair(f, home)
}

fn cleanup_pair(f: &MirFunc, home: u16) -> bool {
    use MirInst::*;
    let Some(pad) = f.cleanup.as_deref() else { return false };
    let [block] = pad.blocks.as_slice() else { return false };
    !pad.opaque_words && pad.ret_ty == Some(MirTy::I64) && pad.ret_hi_ty.is_none()
        && pad.ret_more_tys.is_empty() && pad.ret_layout == MirLayout::Word
        && pad.cleanup.is_none() && pad.homes == f.homes && pad.params.is_empty() && pad.home_base.is_none()
        && matches!(block.insts.as_slice(), [
            HomeLoad { home: h, dest: a }, RcDec { src: x, guard: None, .. },
            HomeLoad { home: 1, dest: b }, RcDec { src: y, guard: None, .. },
            HostInvoke { native_id: common::UNWIND_RESUME_ID, dest_hi: None, args, .. },
            Const { dest: zero, c: MirConst::I64(0) }]
            if *h == home && a == x && b == y && args.is_empty()
            && matches!(&block.term, Some(Terminator::Return { lo: Some(v), hi: None, more }) if v == zero && more.is_empty()))
}

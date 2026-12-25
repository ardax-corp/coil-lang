//! A proof covers only synchronous scalar drops and their direct, acyclic
//! helpers. Checked integer arithmetic may still unwind. The packager and
//! runner derive the same records independently from the final MIR.
use super::*;
use compiler::native_mir::{MirBinOp, MirConst, MirTy};
use std::collections::HashSet;

fn scalar_body(f: &MirFunc, done: &HashSet<Label>, drop: bool) -> bool {
    use MirInst::*;
    if f.cleanup.is_some()
        || f.opaque_words
        || f.ret_ty != Some(MirTy::I64)
        || f.ret_hi_ty.is_some()
        || !f.ret_more_tys.is_empty()
        || f.blocks.is_empty()
        || f.blocks[0].id != f.entry
        || f.pair_twin.is_some()
        || (if drop {
            !matches!(&f.params[..], [arg] if f.ty(*arg)==MirTy::HeapRef)
        } else {
            !f.params.is_empty()
        })
    {
        return false;
    }
    let int = |v| f.ty(v) == MirTy::I64;
    // A drop may have one scalar branch. Each arm either reaches the
    // common return immediately or jumps there after one checked block.
    // Helpers stay single-block. Never use the observed arm as proof.
    let exit = f.blocks.last().unwrap();
    if f.blocks.len() > 1 {
        let Some(Terminator::Br {
            cond,
            taken,
            not_taken,
        }) = f.blocks[0].term
        else {
            return false;
        };
        if !drop || f.ty(cond) != MirTy::Bool || taken == not_taken || f.entry == exit.id {
            return false;
        }
        let mut targets = HashSet::from([taken, not_taken]);
        targets.remove(&exit.id);
        for arm in &f.blocks[1..f.blocks.len() - 1] {
            if arm.id == f.entry
                || !targets.remove(&arm.id)
                || !matches!(arm.term, Some(Terminator::Jump { dest }) if dest == exit.id)
            {
                return false;
            }
        }
        if !targets.is_empty() {
            return false;
        }
    }
    matches!(&exit.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if int(*v)&&more.is_empty())
        && f.blocks.iter().flat_map(|block| &block.insts).all(|i| match i {
            Cmp { dest, ty: MirTy::I64, lhs, rhs, .. } => {
                drop && f.blocks.len() > 1 && int(*lhs) && int(*rhs) && f.ty(*dest) == MirTy::Bool
            }
            Const {
                dest,
                c: MirConst::I64(_),
            }
            | LoadStatic { dest, .. } => int(*dest),
            StoreStatic { value, .. } => int(*value),
            Bin {
                op: MirBinOp::Add,
                ty: MirTy::I64,
                lhs,
                rhs,
                dest,
            } => int(*lhs) && int(*rhs) && int(*dest),
            // Read only an integer word directly from the held receiver.
            // Helpers have no receiver. The collector checks the actual
            // instance width and scalar layout before releasing any edge.
            ProductLoad { dest, object, .. } => drop && *object == f.params[0] && int(*dest),
            KeepAlive { value, .. } => drop && *value == f.params[0],
            Call {
                target,
                args,
                dest,
                dest_hi: None,
                dest_more,
            } => args.is_empty() && int(*dest) && dest_more.is_empty() && done.contains(target),
            _ => false,
        })
}

// Resolve by direct label. Start with no callees, so recursive, missing
// and indirect calls cannot bootstrap their own proof.
fn resolve(
    bodies: &[NativeBody],
    pcs: &HashMap<String, u32>,
    slots: &HashMap<u32, u32>,
) -> Option<(Vec<u8>, Vec<usize>)> {
    let mut labels = HashSet::new();
    let mut ids = HashSet::new();
    let mut indexes = HashSet::new();
    for b in bodies {
        if b.entry.is_some_and(|l| !labels.insert(l)) || pcs.get(&b.name).is_some_and(|p| !ids.insert(*p)) {
            return None;
        }
    }
    if slots.values().any(|i| *i == 0 || !indexes.insert(*i)) {
        return None;
    }
    let mut done = HashSet::new();
    let mut rows = Vec::new();
    let mut order = Vec::new();
    for drop in [false, true] {
        loop {
            let before = order.len();
            for (i, b) in bodies.iter().enumerate() {
                let (Some(l), Some(&pc)) = (b.entry, pcs.get(&b.name)) else {
                    continue;
                };
                if pc == u32::MAX
                    || b.name != b.mir.name
                    || b.name.ends_with("::drop") != drop
                    || done.contains(&l)
                    || !scalar_body(&b.mir, &done, drop)
                {
                    continue;
                }
                if !drop {
                    done.insert(l);
                }
                order.push(i);
                for word in [pc, l.0, slots.get(&pc).copied().unwrap_or(0), u32::from(drop)] {
                    rows.extend_from_slice(&word.to_le_bytes());
                }
            }
            if drop || order.len() == before {
                break;
            }
        }
    }
    Some((rows, order))
}

/// Use the final lowered archive and
/// actual emitted table indices, including zero for interpreted targets.
pub fn offer(bytes: &[u8], table: &[u8]) -> Option<Vec<u8>> {
    let (bodies, pcs) = compiler::native_mir::archive::decode(bytes).ok()?;
    let mut slots = HashMap::new();
    if !table.is_empty() {
        let word = |i: usize| table.get(i..i + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()));
        if table.get(..4)? != b"CWC1" || word(4)? != 1 {
            return None;
        }
        let base = 24usize.checked_add((word(16)? as usize).checked_mul(8)?)?;
        let entries = table.get(base..)?.get(..(word(8)? as usize).checked_mul(8)?)?;
        for e in entries.as_chunks::<8>().0 {
            if slots
                .insert(
                    u32::from_le_bytes(e[..4].try_into().ok()?),
                    u32::from_le_bytes(e[4..].try_into().ok()?),
                )
                .is_some()
            {
                return None;
            }
        }
    }
    let (rows, order) = resolve(&bodies, &pcs, &slots)?;
    if !order.iter().any(|i| bodies[*i].name.ends_with("::drop")) {
        return None;
    }
    Some(rows)
}

#[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
pub fn install(
    bytes: &[u8],
    memory: common::MemoryStrategy,
    compiled: HashMap<u32, machine::native::NativeEntryFn>,
    sites: Vec<NativeSite>,
    proof: &[u8],
) -> Result<(), String> {
    let (bodies, pcs) = compiler::native_mir::archive::decode_executable(bytes, memory)?;
    let slots = compiled
        .iter()
        .map(|(&pc, &entry)| (pc, entry as usize as u32))
        .collect();
    let proposed = resolve(&bodies, &pcs, &slots)
        .filter(|(rows, _)| memory == common::MemoryStrategy::MarkSweep && !proof.is_empty() && rows == proof);
    let program = prepare_mixed(bodies, &pcs, &compiled, sites);
    if let Some((name, why)) = program
        .refused
        .iter()
        .find(|(name, _)| pcs.get(name).is_none_or(|pc| !compiled.contains_key(pc)))
    {
        return Err(format!("`{name}` cannot run: {why}"));
    }
    let mut admit = vec![];
    if let Some((rows, order)) = proposed {
        let mut entries = HashMap::new();
        let unique = program.entries.iter().all(|e| entries.insert(e.pc, e).is_none());
        let bound = unique
            && order.iter().zip(rows.as_chunks::<16>().0).all(|(&i, row)| {
                let word = |k: usize| u32::from_le_bytes(row[k..k + 4].try_into().unwrap());
                let b = &program.keep.bodies[i];
                let Some(e) = entries.get(&word(0)) else { return false };
                !b.refused
                    && b.pc == e.pc
                    && b.is_drop == (word(12) == 1)
                    && b.native.map_or(0, |f| f as usize as u32) == word(8)
                    && program.keep.by_label.get(word(4) as usize) == Some(&(i as u32))
                    && std::ptr::eq(b.program, std::sync::Arc::as_ptr(&program.keep))
                    && e.data == std::ptr::from_ref(b) as usize
                    && std::ptr::fn_addr_eq(e.entry, exec::entry as machine::native::NativeEntryFn)
                    && !e.cleanup
                    && !e.generator
                    && e.ret_words == 1
                    && u32::from(e.arity) == word(12)
                    && e.reads <= e.arity
            });
        if bound {
            // Only the reachable helpers contribute static slots. Fold in
            // dependency order, keeping each drop independent of unrelated code.
            let mut slots: HashMap<u32, Vec<u32>> = HashMap::new();
            for (i, row) in order.into_iter().zip(rows.as_chunks::<16>().0) {
                let b = &program.keep.bodies[i];
                let mut used = Vec::new();
                let mut last_field = None;
                // Include receiver fields, statics and helpers from both arms.
                for inst in b.mir.blocks.iter().flat_map(|block| &block.insts) {
                    match inst {
                        MirInst::LoadStatic { slot, .. } | MirInst::StoreStatic { slot, .. } => used.push(*slot),
                        MirInst::ProductLoad { slot, .. } => last_field = last_field.max(Some(*slot)),
                        MirInst::Call { target, .. } => used.extend_from_slice(&slots[&target.0]),
                        _ => {}
                    }
                }
                used.sort_unstable();
                used.dedup();
                if b.is_drop {
                    admit.push((*entries[&b.pc], used, last_field));
                } else {
                    slots.insert(u32::from_le_bytes(row[4..8].try_into().unwrap()), used);
                }
            }
        }
    }
    let drop_bodies = program.keep.bodies.iter().filter(|b| b.is_drop).count();
    // SAFETY: same executable hook validation and keeper as install_section_mixed.
    // The accepted entries, helper graph and static uses above are bound to it.
    let code = unsafe { program.into_code(true).with_synchronous_drops(admit, drop_bodies) };
    machine::native::install_shared_for_next_run(Arc::new(code));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::native_mir::MirBlock;

    #[test]
    fn bind_only_complete_resolved_call_trees() {
        let mut helper = MirFunc::new("inc");
        helper.types = vec![MirTy::I64];
        helper.ret_ty = Some(MirTy::I64);
        let mut block = MirBlock::new(helper.entry);
        block.insts = vec![MirInst::Const {
            dest: ValueId(0),
            c: MirConst::I64(0),
        }];
        block.term = Some(Terminator::Return {
            lo: Some(ValueId(0)),
            hi: None,
            more: vec![],
        });
        helper.blocks = vec![block];
        let call = |target, dest| MirInst::Call {
            target: Label(target),
            args: vec![],
            dest: ValueId(dest),
            dest_hi: None,
            dest_more: vec![],
        };
        let mut owner = MirFunc::new("Item::drop");
        owner.types = vec![MirTy::HeapRef, MirTy::I64];
        owner.params = vec![ValueId(0)];
        owner.ret_ty = Some(MirTy::I64);
        let mut block = MirBlock::new(owner.entry);
        block.insts = vec![call(1, 1)];
        block.term = Some(Terminator::Return {
            lo: Some(ValueId(1)),
            hi: None,
            more: vec![],
        });
        owner.blocks = vec![block];
        let mut bodies = [
            NativeBody {
                name: owner.name.clone(),
                entry: Some(Label(2)),
                mir: owner,
            },
            NativeBody {
                name: helper.name.clone(),
                entry: Some(Label(1)),
                mir: helper,
            },
        ];
        let mut pcs = HashMap::from([("inc".into(), 7), ("Item::drop".into(), 8)]);
        let slots = HashMap::from([(7, 12), (8, 13)]);
        let (rows, order) = resolve(&bodies, &pcs, &slots).unwrap();
        assert_eq!(order, [1, 0]);
        assert_ne!(rows, resolve(&bodies, &pcs, &HashMap::new()).unwrap().0);
        assert!(resolve(&bodies, &pcs, &HashMap::from([(7, 12), (8, 12)])).is_none());
        pcs.remove("inc");
        assert!(resolve(&bodies, &pcs, &slots).unwrap().1.is_empty());
        pcs.insert("inc".into(), 7);
        bodies[1].mir.blocks[0].insts = vec![call(1, 0)];
        assert!(resolve(&bodies, &pcs, &slots).unwrap().1.is_empty());
    }
}

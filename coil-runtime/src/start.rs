//! A program's start as a body, and what of the runtime it takes.

use std::collections::HashMap;

use compiler::native_mir::{BlockId, Label, MirBlock, MirConst, MirFunc, MirInst, MirTy, NativeBody, Terminator, ValueId};

/// An AOT executable's start as a body (`__start`): the program's startup
/// in order (each `Init`'s word stored in its static, each `Call` made,
/// each `Restore` a `startup_restore` call), then `main`. Its payload then
/// is data only: the driver calls this body as the program's `main` and
/// walks no startup (`docs/internals/native.md`, "Native start").
/// `body_ids` names each body's id; `Err` names a step no body has.
pub fn start_body(bodies: &[NativeBody], body_ids: &HashMap<String, u32>, startup: &[common::StartupOp], main: Option<u32>) -> Result<NativeBody, String> {
    let by_id: HashMap<u32, &NativeBody> = bodies.iter().filter_map(|b| Some((*body_ids.get(&b.name)?, b))).collect();
    let mut f = MirFunc::new(common::NATIVE_START_NAME);
    f.ret_ty = Some(MirTy::I64);
    let mut b = MirBlock::new(BlockId(0));
    let val = |f: &mut MirFunc, ty: MirTy| {
        f.types.push(ty);
        ValueId(f.types.len() as u32 - 1)
    };
    let call = |f: &mut MirFunc, b: &mut MirBlock, id: u32| -> Result<ValueId, String> {
        let body = by_id.get(&id).ok_or_else(|| format!("no body {id} for the start"))?;
        let target = body.entry.ok_or_else(|| format!("`{}` has no entry label", body.name))?;
        let dest = val(f, body.mir.ret_ty.unwrap_or(MirTy::I64));
        let dest_hi = body.mir.ret_hi_ty.map(|t| val(f, t));
        let dest_more = body.mir.ret_more_tys.iter().map(|&t| val(f, t)).collect();
        b.insts.push(MirInst::Call { dest, dest_hi, dest_more, target, args: Vec::new() });
        Ok(dest)
    };
    for op in startup {
        match *op {
            common::StartupOp::Init { entry, slot } => {
                let value = call(&mut f, &mut b, entry)?;
                let dest = val(&mut f, MirTy::Bool);
                b.insts.push(MirInst::StoreStatic { dest, slot, value });
            }
            common::StartupOp::Call { entry } => {
                call(&mut f, &mut b, entry)?;
            }
            common::StartupOp::Restore { at } => {
                let c = val(&mut f, MirTy::I64);
                b.insts.push(MirInst::Const { dest: c, c: MirConst::I64(i64::from(at)) });
                let dest = val(&mut f, MirTy::I64);
                b.insts.push(MirInst::HostInvoke { dest, dest_hi: None, native_id: common::STARTUP_RESTORE_ID, layout: 0, args: vec![c] });
            }
        }
    }
    if let Some(m) = main {
        call(&mut f, &mut b, m)?;
    }
    let zero = val(&mut f, MirTy::I64);
    b.insts.push(MirInst::Const { dest: zero, c: MirConst::I64(0) });
    b.term = Some(Terminator::Return { lo: Some(zero), hi: None, more: Vec::new() });
    f.blocks = vec![b];
    Ok(NativeBody { name: common::NATIVE_START_NAME.to_string(), entry: None, mir: f })
}

/// The name of test case `n`'s start, with `n` after it ([`case_starts`]).
pub const CASE_START_PREFIX: &str = "__coil_case_start_";

/// In a program compiled with a body per test case
/// ([`compiler::TEST_CASE_WRAPPER`]): a start per case, numbered as the
/// case's body (`__zs_test_<n>`, whose number a run selects), as
/// [`start_body`] makes the program's, that runs the case's body in place
/// of `main`. `coil test` runs each case as a program of
/// its own this way, from one module.
pub fn case_starts(bodies: &[NativeBody], body_ids: &HashMap<String, u32>, startup: &[common::StartupOp]) -> Result<Vec<NativeBody>, String> {
    let mut cases: Vec<(usize, u32)> = body_ids.iter().filter_map(|(name, &pc)| Some((name.strip_prefix(compiler::TEST_CASE_WRAPPER)?.parse().ok()?, pc))).collect();
    cases.sort_unstable();
    cases
        .into_iter()
        .map(|(k, pc)| {
            let mut start = start_body(bodies, body_ids, startup, Some(pc))?;
            start.name = format!("{CASE_START_PREFIX}{k}");
            start.mir.name = start.name.clone();
            Ok(start)
        })
        .collect()
}

/// The number of the case a body starts, by its name.
pub fn case_number(name: &str) -> Option<usize> {
    name.strip_prefix(CASE_START_PREFIX)?.parse().ok()
}

/// Whether the program has a type that can close a reference cycle.
pub fn may_cycle(bodies: &[NativeBody]) -> bool {
    let register = common::host_native_id("gc_register_finalizer").map(|id| id as u16);
    bodies.iter().any(|b| b.mir.blocks.iter().flat_map(|block| &block.insts).any(|inst| {
        matches!(inst, MirInst::HostInvoke { native_id, args, .. } if Some(native_id) == register.as_ref()
            && args.first().and_then(|&a| const_i64(&b.mir, a)).is_none_or(|w| w & i64::from(common::CYCLIC_TYPE_FLAG) != 0))
    }))
}

/// Those of `bodies` that running the ones of `entries` can reach: what
/// they call, and the code of the function values they make.
pub fn reached(bodies: &[NativeBody], entries: impl Iterator<Item = usize>) -> Vec<NativeBody> {
    let by_label: HashMap<Label, usize> = bodies.iter().enumerate().filter_map(|(i, b)| Some((b.entry?, i))).collect();
    let mut seen = vec![false; bodies.len()];
    let mut work: Vec<usize> = entries.collect();
    while let Some(i) = work.pop() {
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        let mut f = Some(&bodies[i].mir);
        while let Some(g) = f {
            let named = g.blocks.iter().flat_map(|b| &b.insts).flat_map(named_labels);
            work.extend(named.chain(g.tail_targets.iter().copied()).chain(g.pair_twin).filter_map(|l| by_label.get(&l).copied()));
            f = g.cleanup.as_deref();
        }
    }
    bodies.iter().zip(seen).filter(|(_, seen)| *seen).map(|(b, _)| b.clone()).collect()
}

/// The labels `inst` names: a call's target, a function value's or code
/// pointer's code, a two-word call's `unpair`.
pub fn named_labels(inst: &MirInst) -> Vec<Label> {
    use compiler::native_mir::MirAllocKind as K;
    match inst {
        MirInst::Call { target, .. } | MirInst::CodePtr { target, .. } => vec![*target],
        MirInst::CallIndirect { pair, .. } => pair.iter().map(|&(_, l)| l).collect(),
        MirInst::Alloc { kind: K::Fn { target, .. } | K::PolyFn { target } | K::PolyFnCapture { target, .. } | K::Coro { target }, .. } => vec![*target],
        _ => Vec::new(),
    }
}

/// The constant `v` holds, when a `Const` defines it.
fn const_i64(f: &MirFunc, v: ValueId) -> Option<i64> {
    f.blocks.iter().flat_map(|b| &b.insts).find_map(|i| match i {
        MirInst::Const { dest, c: MirConst::I64(k) } if *dest == v => Some(*k),
        _ => None,
    })
}

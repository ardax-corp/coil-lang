//! Equality with the reader's built-ins is conditional evidence about
//! code, never a grant to execute a hook or publish a frame.
use super::*;
use crate::{macros, native_mir};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    Retain,
    Release,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Retain => "mem_rc::retain",
            Self::Release => "mem_rc::release",
        }
    }

    fn delta(self) -> i64 {
        match self {
            Self::Retain => 1,
            Self::Release => -1,
        }
    }
}

// Like coil-native's embedded_hooks, but reject an unexpected reference
// input. No compile, cache or module path is supplied by the archive.
fn embedded(options: common::MemoryOptions) -> Option<Vec<NativeBody>> {
    native_mir::without_native_capture(|| {
        let mut p = crate::Pipeline::new();
        native_mir::start_native_capture();
        let result = p.compile_src("fn main() {}");
        let bodies = native_mir::take_native_capture();
        result.ok()?;
        let path = macros::mem_rc_module_path();
        if p.memory() != common::MemoryStrategy::Counting || p.registered_strategy().is_some() || p.memory_options() != options
            || macros::embedded_module(&path)? != macros::MEM_RC_MODULE
            || !p.discovered_files().contains(&path)
            || p.discovered_files().iter().any(|file| Some(file.as_path()) != p.entry_file()
                && macros::embedded_source(file).is_none())
        {
            return None;
        }
        Some(bodies)
    })
}

fn unique(bodies: &[NativeBody], role: Role) -> Option<&NativeBody> {
    let name = role.name();
    let mut hits = bodies.iter().filter(|b| b.name == name || b.mir.name == name);
    let body = hits.next()?;
    (body.name == name && body.mir.name == name && hits.next().is_none()).then_some(body)
}

// Check ordinary linkage independently of the reserved dispatch tables.
// code_targets includes cleanup and pair references but excludes AllocAt.
fn private_label(program: &VerifiedProgram, label: Label) -> bool {
    for b in &program.bodies {
        if b.mir.code_targets().contains(&label) {
            return false;
        }
        let mut frame = Some(&b.mir);
        while let Some(f) = frame {
            if f.tail_targets.contains(&label) || f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i,
                MirInst::AllocAt { .. } | MirInst::CallIndirect { .. } | MirInst::Ffi { .. } | MirInst::ExternCall { .. }))
            {
                return false;
            }
            frame = f.cleanup.as_deref();
        }
    }
    true
}

fn operands<const N: usize>(f: &MirFunc, value: ValueId, primitive: u16) -> Option<[ValueId; N]> {
    let MirInst::HostInvoke { dest, dest_hi: None, layout: 0, native_id, args } = f.def_inst(value)? else { return None };
    if *dest != value || *native_id != primitive || args.iter().chain([dest]).any(|v| f.types.get(v.index()) != Some(&MirTy::I64)) {
        return None;
    }
    args.as_slice().try_into().ok()
}

fn count_address(f: &MirFunc, address: ValueId, word: ValueId) -> Option<()> {
    let [base, offset] = operands(f, address, common::NUM_WRAPPING_ADD_ID)?;
    let MirInst::Bin { op: MirBinOp::BitAnd, ty: MirTy::I64, lhs, rhs, .. } = f.def_inst(base)? else { return None };
    let [index] = operands(f, offset, common::MEM_LAYOUT_ID)?;
    (*lhs == word && f.const_of(*rhs)? == MirConst::I64(-2)
        && f.const_of(index)? == MirConst::I64(common::memory_layout::HEADER_COUNT)).then_some(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct HeaderCount32 {
    pub role: Role,
    pub hook: Label,
    pub block: BlockId,
    pub op: usize,
    pub word: ValueId,
}

fn typed_store(body: &NativeBody, role: Role) -> Option<HeaderCount32> {
    let f = &body.mir;
    let [word] = *f.params.as_slice() else { return None };
    if f.types.get(word.index()) != Some(&MirTy::I64) || f.cleanup.is_some() || !f.code_targets().is_empty() {
        return None;
    }
    let mut site = None;
    for b in &f.blocks {
        for (op, inst) in b.insts.iter().enumerate() {
            if !matches!(inst, MirInst::HostInvoke { native_id: common::MEM_STORE32_ID, .. }) {
                continue;
            }
            let [address, value] = operands(f, inst.dest(), common::MEM_STORE32_ID)?;
            let [old, delta] = operands(f, value, common::NUM_WRAPPING_ADD_ID)?;
            let [load] = operands(f, old, common::MEM_LOAD32_ID)?;
            count_address(f, load, word)?;
            count_address(f, address, word)?;
            if site.is_some() || f.const_of(delta)? != MirConst::I64(role.delta()) {
                return None;
            }
            site = Some(HeaderCount32 { role, hook: body.entry?, block: b.id, op, word });
        }
    }
    site
}

fn check(program: &VerifiedProgram, reference: &[NativeBody], role: Role) -> Option<HeaderCount32> {
    let body = unique(&program.bodies, role)?;
    let canonical = unique(reference, role)?;
    let path = macros::mem_rc_module_path();
    let mut source = false;
    if body.entry != canonical.entry || body.mir != canonical.mir || program.ids.contains_key(role.name())
        || !private_label(program, body.entry?)
    {
        return None;
    }
    for loc in body.mir.value_locs.values().chain(body.mir.op_locs.values()).chain(body.mir.term_locs.values()) {
        if loc.file != common::DebugLoc::unknown().file {
            if program.program.source_files.get(loc.file as usize)? != path.to_str()? || loc.scope != 0 {
                return None;
            }
            source = true;
        }
    }
    source.then_some(())?;
    typed_store(body, role)
}

// Only the explicit unguarded owner operations are candidates for
// inlining. An unwind home holds an integer word and uses the helper.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct OwnerCounts {
    pub task: Label,
    pub allocation: ValueId,
    pub home: u16,
    pub acquire: (ValueId, HeaderCount32),
    pub release: (ValueId, HeaderCount32),
    pub cleanup_helper: ValueId,
}

fn bind(program: &VerifiedProgram, wait: &Direct, pair: [HeaderCount32; 2]) -> Option<OwnerCounts> {
    let [retain, release] = pair;
    let task = &program.bodies.get(wait.ordinal)?.mir;
    let [block] = task.blocks.as_slice() else { return None };
    let MirInst::Alloc { kind: MirAllocKind::Object { .. }, .. } = task.def_inst(wait.owner)? else { return None };
    let mut owner_ops = block.insts.iter().enumerate().filter_map(|(op, i)| {
        let event = task.frame_transition(i).ok()?;
        (event.source == wait.owner).then_some((op, event))
    });
    let (before, acquire) = owner_ops.next()?;
    let (after, retire) = owner_ops.next()?;
    if owner_ops.next().is_some() || before >= wait.op || after <= wait.op
        || !acquire.inline_eligible() || acquire.releases() || retain.role != Role::Retain
        || !retire.inline_eligible() || !retire.releases() || release.role != Role::Release
    {
        return None;
    }
    let pad = task.cleanup.as_ref()?;
    let [load, dec, ..] = pad.blocks.first()?.insts.as_slice() else { return None };
    let helper = pad.frame_transition(dec).ok()?;
    if !matches!(load, MirInst::HomeLoad { home, dest } if *home == wait.home && *dest == helper.source)
        || !helper.releases() || helper.guard.is_some() || helper.representation != MirTy::I64
    {
        return None;
    }
    Some(OwnerCounts {
        task: wait.entry, allocation: wait.owner, home: wait.home,
        acquire: (acquire.token, retain), release: (retire.token, release), cleanup_helper: helper.token,
    })
}

pub(super) fn pair(program: &VerifiedProgram, effects: &OpenEffects<'_>) -> Option<OwnerCounts> {
    let reference = embedded(program.program.memory_options)?;
    let pair = [check(program, &reference, Role::Retain)?, check(program, &reference, Role::Release)?];
    for site in &pair {
        let mut stores = effects.stores.iter().filter(|s| s.0 == site.hook);
        if stores.next()? != &(site.hook, site.block, site.op, common::MEM_STORE32_ID) || stores.next().is_some() {
            return None;
        }
    }
    bind(program, &effects.wait, pair)
}

#[test]
fn the_other_count_operation_is_not_a_witness_for_this_store() {
    let reference = embedded(common::MemoryOptions::default()).unwrap();
    for (role, other) in [(Role::Retain, Role::Release), (Role::Release, Role::Retain)] {
        let body = unique(&reference, role).unwrap();
        assert!(typed_store(body, role).is_some());
        assert!(typed_store(body, other).is_none());
    }
}

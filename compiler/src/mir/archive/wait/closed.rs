//! Archive-only partial proof. Inspection never grants a wait view.
use super::*;
use crate::mir::{BlockId, MirBinOp};
mod count;

const SOURCE: &str = include_str!("../../../../tests/fixtures/wait_closed.coil");

fn compile(source: &str) -> rkyv::util::AlignedVec {
    let mut pipeline = crate::Pipeline::new();
    pipeline.bind_workspace_language_roots();
    crate::native_mir::start_native_capture();
    let constants = pipeline.compile_src(source).unwrap();
    let bodies = crate::native_mir::take_native_capture();
    let ids = pipeline.program_debug_full().fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
    let program = pipeline.archive(constants, |d| super::super::encode(&bodies, &ids, &d.inline_scopes));
    let archive = rkyv::to_bytes::<rkyv::rancor::Error>(&program).unwrap();
    assert!(Capture::issue(&bodies, &ids, &archive).is_some());
    archive
}

fn host(i: &MirInst, name: &str, args: &[ValueId]) -> Option<ValueId> {
    let MirInst::HostInvoke { native_id, layout: 0, dest_hi: None, args: actual, dest } = i else { return None };
    (common::host_native_id(name)? == usize::from(*native_id) && actual == args).then_some(*dest)
}

fn entry(program: &VerifiedProgram, pc: u32) -> Option<&NativeBody> {
    program.bodies.iter().find(|b| program.ids.get(&b.name) == Some(&pc))
}

// The two startup initializers and registration return a scalar zero.
// The drop body can only update one scalar static, with no self escape.
fn returning_zero(f: &MirFunc) -> Option<&[MirInst]> {
    let [b] = f.blocks.as_slice() else { return None };
    let Terminator::Return { lo: Some(result), hi: None, more } = b.term.as_ref()? else { return None };
    let ops = match b.insts.as_slice() {
        [ops @ .., MirInst::KeepAlive { value, .. }] if f.params == [*value] => ops,
        ops if f.params.is_empty() => ops,
        _ => return None,
    };
    let [prefix @ .., MirInst::Const { dest, c: MirConst::I64(0) }] = ops else { return None };
    (result == dest && more.is_empty() && f.cleanup.is_none() && f.homes.is_empty()).then_some(prefix)
}

fn registered_drop(f: &MirFunc, type_id: u32) -> Option<Label> {
    use MirInst::*;
    let [Const { dest: tag, c: MirConst::I64(bits) }, CodePtr { dest: ptr, target }, invoke] = returning_zero(f)? else { return None };
    host(invoke, "gc_register_finalizer", &[*tag, *ptr])?;
    (f.params.is_empty() && type_id < common::EARLY_DROP_FLAG
        && *bits == i64::from(type_id | common::EARLY_DROP_FLAG)).then_some(*target)
}

fn counter(f: &MirFunc) -> Option<u32> {
    use MirInst::*;
    let [receiver] = f.params.as_slice() else { return None };
    let [LoadStatic { slot, dest: old }, Const { dest: one, c: MirConst::I64(1) },
        Bin { dest: sum, op: MirBinOp::Add, ty: MirTy::I64, lhs, rhs },
        StoreStatic { slot: to, value, .. }] = returning_zero(f)? else { return None };
    (f.types.get(receiver.index()) == Some(&MirTy::HeapRef) && slot == to && old == lhs && one == rhs && sum == value).then_some(*slot)
}

// Check the straight-line handoff through join. No other invocation,
// alias or branch can intervene in this prefix.
fn joined(f: &MirFunc, task: Label) -> Option<()> {
    use MirInst::*;
    let [open, new, Alloc { dest: coro, kind: MirAllocKind::Coro { target }, elems, kinds: 0 }, rest @ ..] =
        f.blocks.first()?.insts.as_slice() else { return None };
    let scope = host(open, "task_scope_open", &[])?;
    let key = host(new, "task_cond_new", &[])?;
    if !f.params.is_empty() || *target != task || elems != &[key] || !spawned(f, rest, *coro) {
        return None;
    }
    let (alias, home, rest) = acquire(rest, *coro)?;
    // spawned already checked the clear and decrement after task_spawn.
    let [spawn, _, _, _, park, collect, signal, join, close, again, ..] = rest else { return None };
    let handle = host(spawn, "task_spawn", &[scope, alias])?;
    host(park, "task_yield", &[])?;
    host(collect, "gc_collect", &[])?;
    host(signal, "task_cond_notify", &[key])?;
    host(join, "task_join", &[handle])?;
    host(close, "task_scope_close", &[scope])?;
    host(again, "gc_collect", &[])?;
    (home == 0 && f.homes == [MirTy::I64; 2] && cleanup_pair(f, home)).then_some(())
}

// An outstanding obligation is never an authority to install WaitOwners.
// Reserve every implicit strategy entry, even if its label has no callers.
#[derive(Debug)]
struct OpenEffects<'a> {
    wait: Direct,
    drop_entry: Label,
    hooks: Vec<(&'a str, Label)>,
    // Exact sites where a raw write requires separate context provenance.
    stores: Vec<(Label, BlockId, usize, u16)>,
}

fn inspect(program: &VerifiedProgram) -> Option<OpenEffects<'_>> {
    use crate::macros::{MEM_RC_HOOKS, SLAB_HOOKS, STACK_HOOKS, is_memory_hook};
    let p = &program.program;
    if p.static_word_kinds != [WORD_SCALAR; 2] || p.strategy_type != "mem::Counting" {
        return None;
    }
    let [wait]: [Direct; 1] = program.records().try_into().ok()?;
    let task = &program.bodies[wait.ordinal].mir;
    let MirInst::Alloc { kind: MirAllocKind::Object { type_id, .. }, .. } = task.def_inst(wait.owner)? else { return None };
    let output = task.blocks[0].insts.iter().find_map(|i| match i {
        MirInst::StoreStatic { slot, .. } => Some(*slot),
        _ => None,
    })?;

    let [StartupOp::Call { entry: setup }, StartupOp::Init { entry: first, slot: 0 },
        StartupOp::Init { entry: second, slot: 1 }] = p.startup.as_slice() else { return None };
    let setup = entry(program, *setup)?;
    let drop_entry = registered_drop(&setup.mir, *type_id)?;
    let drop_body = program.bodies.iter().find(|b| b.entry == Some(drop_entry))?;
    let drops = counter(&drop_body.mir)?;
    if drops >= p.static_slot_count || drops == output {
        return None;
    }
    let first = entry(program, *first)?;
    let second = entry(program, *second)?;
    for init in [first, second] {
        if !init.mir.params.is_empty() || !returning_zero(&init.mir)?.is_empty() {
            return None;
        }
    }
    let main = entry(program, p.main?)?;
    joined(&main.mir, wait.entry)?;

    let mut app = HashSet::new();
    for body in [main, setup, first, second, drop_body, &program.bodies[wait.ordinal]] {
        let f = &body.mir;
        if !app.insert(body.entry?) || !program.ids.contains_key(&body.name) || is_memory_hook(&f.name)
            || f.entry != BlockId(0) || f.opaque_words || f.home_base.is_some() || !f.region_allocs.is_empty()
            || !f.tail_targets.is_empty() || f.pair_twin.is_some()
        {
            return None;
        }
    }
    let mut expected: HashSet<_> = MEM_RC_HOOKS.into_iter().chain(STACK_HOOKS).chain(SLAB_HOOKS).collect();
    let mut hooks = Vec::new();
    let mut stores = Vec::new();
    for body in &program.bodies {
        if app.contains(&body.entry?) {
            continue;
        }
        if !expected.remove(body.name.as_str()) || body.mir.name != body.name || program.ids.contains_key(&body.name) {
            return None;
        }
        hooks.push((body.name.as_str(), body.entry?));
        for block in &body.mir.blocks {
            for (op, inst) in block.insts.iter().enumerate() {
                if let MirInst::HostInvoke { native_id, .. } = inst
                    && matches!(*native_id, common::MEM_STORE8_ID | common::MEM_STORE16_ID | common::MEM_STORE32_ID | common::MEM_STORE64_ID)
                {
                    stores.push((body.entry?, block.id, op, *native_id));
                }
            }
        }
    }
    expected.is_empty().then_some(OpenEffects { wait, drop_entry, hooks, stores })
}

#[test]
fn closed_wait_effects() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    const READER: &str = "COIL_TEST_WAIT_EFFECT_READER";
    if std::env::var_os(READER).is_none() {
        let bytes = compile(SOURCE);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "mir::archive::wait::closed::closed_wait_effects", "--nocapture"])
            .env(READER, "1")
            .stdin(Stdio::piped()).stdout(Stdio::piped())
            .spawn().unwrap();
        child.stdin.take().unwrap().write_all(&bytes).unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stdout).contains("checked wait effects"));
        return;
    }

    // Only the ordinary compiler fixture crosses the pipe. No optional
    // metadata, receipt, runtime or original capture is consulted here.
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes).unwrap();
    let mut aligned = rkyv::util::AlignedVec::<16>::new();
    aligned.extend_from_slice(&bytes);
    let program = common::decode_archived_program(&aligned).unwrap();
    let decoded = VerifiedProgram::verify(program).unwrap();
    let effects = inspect(&decoded).expect("local effects");
    let pair = count::pair(&decoded, &effects).expect("reader counting hooks");
    println!("two conditional count stores: {pair:?}");
    assert_eq!(decoded.bodies[effects.wait.ordinal].name, "direct_wait");
    assert_eq!(effects.wait.home, 0);
    assert!(decoded.bodies.iter().any(|b| b.entry == Some(effects.drop_entry) && b.name == "Token::drop"));
    let (_, release) = effects.hooks.iter().find(|(name, _)| *name == "mem_rc::release").unwrap();
    assert!(effects.stores.iter().any(|(label, _, _, _)| label == release));
    assert!(decoded.bodies.iter().all(|b| b.mir.wait_owners.is_none()));
    println!("checked wait effects, {} reserved hooks, {} raw store sites", effects.hooks.len(), effects.stores.len());
}

#[test]
fn cancellation_keeps_the_same_local_owner_but_needs_a_different_caller_proof() {
    let cancel = SOURCE.replace("task_cond_notify(key)", "task_cancel(id)")
        .replace("task_cond_notify", "task_cancel")
        .replace("value != 11", "value != 0");
    let bytes = compile(&cancel);
    let decoded = VerifiedProgram::verify(common::decode_archived_program(&bytes).unwrap()).unwrap();
    assert_eq!(decoded.records().len(), 1);
    assert!(inspect(&decoded).is_none());
    assert!(decoded.bodies.iter().all(|b| b.mir.wait_owners.is_none()));
}

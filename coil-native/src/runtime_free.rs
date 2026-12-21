//! Closed, restricted AOT profile. Consume the ordinary frontend's typed MIR.
//! No dynamic dispatch, fallback imports or hidden runtime entry point.
use compiler::native_mir::{self, *};
use cranelift_codegen::ir::{
    Type,
    types::{I32, I64},
};
use std::collections::BTreeSet;

#[allow(dead_code)]
#[path = "../../machine/bootstrap_native.rs"]
mod bootstrap_native;
pub(crate) use bootstrap_native::{
    AtomicWord, addressable_words, float_binary, float_condition, number_cast,
};

mod buffers;
mod cleanup;
mod groups;
pub mod literals;
mod pairs;
mod record;
mod statics;
mod text;
pub use cleanup::Registry;
mod bootstrap_bytes {
    use super::*;
    pub fn abi(name: &str) -> (&'static [Type], Option<Type>) {
        match name {
            "getchar" => (&[], Some(I32)),
            "putchar" => (&[I32], Some(I32)),
            "GetProcessHeap" => (&[], Some(I64)),
            "HeapAlloc" => (&[I64, I32, I64], Some(I64)),
            "HeapFree" => (&[I64, I32, I64], Some(I32)),
            "malloc"
            | "strlen"
            | "coil_bootstrap_system_alloc"
            | "coil_bootstrap_rf_drop"
            | "coil_bootstrap_rf_detach_words"
            | "rf_literal"
            | "rf_items"
            | "rf_string_items"
            | "rf_view_length"
            | "coil_bootstrap_rf_release"
            | "rf_mkdir_one"
            | "rf_count"
            | "rf_report_panic"
            | "rf_exit" => (&[I64], Some(I64)),
            "free" => (&[I64], None),
            "memcpy" | "coil_bootstrap_rf_slice" | "coil_bootstrap_rf_assign" => {
                (&[I64, I64, I64], Some(I64))
            }
            "coil_bootstrap_rf_pop" | "rf_valid_text" | "rf_channel_poll" | "rf_write" => {
                (&[I64, I64], Some(I64))
            }
            "rf_arg"
            | "coil_bootstrap_rf_adopt"
            | "coil_bootstrap_rf_byte_view"
            | "coil_bootstrap_rf_reserve_words"
            | "coil_bootstrap_rf_zero_words"
            | "coil_bootstrap_string_offset"
            | "rf_equal"
            | "rf_compare"
            | "coil_bootstrap_rf_output"
            | "coil_bootstrap_rf_concat"
            | "coil_bootstrap_system_free"
            | "rf_start" => (&[I64, I64], Some(I64)),
            "coil_bootstrap_rf_append" => (&[I64, I64, I64, I64], Some(I64)),
            "rf_dir_open" | "rf_dir_next" | "rf_dir_sort" | "rf_wait" | "rf_take"
            | "rf_started" => (&[I64], Some(I64)),
            _ => unreachable!(),
        }
    }
}

fn scalar(i: &MirInst) -> bool {
    if let MirInst::HostInvoke {
        native_id:
            common::NUM_WRAPPING_ADD_ID | common::NUM_WRAPPING_SUB_ID | common::NUM_WRAPPING_MUL_ID,
        dest_hi: None,
        args,
        ..
    } = i
    {
        return args.len() == 2;
    }
    matches!(
        i,
        MirInst::Const {
            c: MirConst::I64(_),
            ..
        } | MirInst::Bin {
            ty: MirTy::I64,
            op: MirBinOp::BitAnd | MirBinOp::BitOr | MirBinOp::Xor,
            ..
        }
    )
}

// Direct imports skip the three dynamic lookup operands. Reuse a
// dominating word there to maintain the MIR extern-call arity invariant.
fn direct(dest: ValueId, symbol: &str, inputs: &[ValueId]) -> MirInst {
    direct_with_word(dest, symbol, inputs, inputs[0])
}

// A zero-argument import still needs three dominating lookup operands
// in MIR. They are never part of the native signature.
fn direct_with_word(dest: ValueId, symbol: &str, inputs: &[ValueId], word: ValueId) -> MirInst {
    let mut args = vec![word; 3];
    args.extend_from_slice(inputs);
    MirInst::ExternCall {
        dest,
        args,
        sig: Box::new(MirExternSig {
            symbol: symbol.into(),
            params: vec![common::tag::INT; inputs.len()],
            ret: common::tag::INT,
            variadic: None,
            structs: vec![],
        }),
    }
}

fn binding(insts: &[MirInst], symbol: &str, slots: [u32; 3]) -> Option<ValueId> {
    use MirInst::*;
    let [
        LoadStatic { dest: a, slot: x },
        LoadStatic { dest: b, slot: y },
        LoadStatic { dest: c, slot: z },
        ExternCall { dest, sig, args },
    ] = insts
    else {
        return None;
    };
    let n = bootstrap_bytes::abi(symbol).0.len();
    (sig.symbol == symbol
        && sig.params == vec![common::tag::INT; n]
        && sig.ret == common::tag::INT
        && sig.variadic.is_none()
        && sig.structs.is_empty()
        && args.len() == 3 + n
        && args[..3] == [*a, *b, *c]
        && [*x, *y, *z] == slots)
        .then_some(*dest)
}

#[derive(Default)]
struct Transfers {
    exits: bool,
    joins: Vec<ValueId>,
    start: Option<(BlockId, ValueId)>,
}

// Incoming ownership must agree at every merge. A successful start
// introduces one SSA handle, and only join may consume it. Disallow
// carrying live handles through a loop or out of main.
fn balanced(main: &MirFunc, ops: &[Transfers]) -> Option<()> {
    let mut incoming = vec![None; main.blocks.len()];
    incoming[main.entry.index()] = Some(BTreeSet::new());
    let mut todo = vec![main.entry];
    while let Some(id) = todo.pop() {
        let mut live = incoming[id.index()].clone()?;
        let op = &ops[id.index()];
        for h in &op.joins {
            if !live.remove(h) {
                return None;
            }
        }
        let term = main.blocks[id.index()].term.as_ref()?;
        if (op.exits || matches!(term, Terminator::Return { .. })) && !live.is_empty() {
            return None;
        }
        for next in term.successors() {
            let mut edge = live.clone();
            if let Some((success, h)) = op.start
                && success == next
                && !edge.insert(h)
            {
                return None;
            }
            if next.index() <= id.index() && !edge.is_empty() {
                return None;
            }
            match &incoming[next.index()] {
                Some(prev) if *prev != edge => return None,
                Some(_) => (),
                None => {
                    incoming[next.index()] = Some(edge);
                    todo.push(next);
                }
            }
        }
    }
    incoming.iter().all(Option::is_some).then_some(())
}

fn specialize<'a>(
    f: &mut MirFunc,
    bodies: &'a [NativeBody],
    imports: &[&str],
    text: bool,
    helper: bool,
) -> Option<Vec<&'a MirFunc>> {
    use MirInst::*;
    // Signed remainder has no exceptional input with a positive divisor.
    // A dynamic divisor needs a dominating check or a checked internal
    // length. Source-level FFI cannot bind the reserved rf_ namespace.
    let positive: BTreeSet<_> = f
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| match i {
            Const {
                dest,
                c: MirConst::I64(n),
            } if *n > 0 => Some(*dest),
            ExternCall { dest, sig, .. } if text && sig.symbol == "rf_checked_length" => Some(*dest),
            _ => None,
        })
        .collect();
    let preds = f.preds();
    let guarded: BTreeSet<_> = f
        .blocks
        .iter()
        .filter_map(|b| {
            let Some(Terminator::Br {
                cond,
                taken,
                not_taken,
            }) = b.term
            else {
                return None;
            };
            if taken == not_taken || taken == f.entry || preds[taken.index()].as_slice() != [b.id] {
                return None;
            }
            b.insts.iter().find_map(|i| match i {
                Cmp {
                    dest,
                    op: MirCmpOp::Gt,
                    ty: MirTy::I64,
                    lhs,
                    rhs,
                } if *dest == cond && positive.contains(rhs) => Some((taken, *lhs)),
                _ => None,
            })
        })
        .collect();
    let mut workers: Vec<&MirFunc> = Vec::new();
    let mut ops = Vec::new();
    // Values eliminated or repurposed by specialization may never be
    // inspected by the surrounding scalar code (including phi edges).
    let mut private = BTreeSet::new();
    let mut public = BTreeSet::new();
    for b in &mut f.blocks {
        let mut op = Transfers::default();
        let original = std::mem::take(&mut b.insts);
        let mut body = &original[..];
        let mut literal = None;
        while let Some((i, rest)) = body.split_first() {
            match i {
                Alloc {
                    dest,
                    kind:
                        MirAllocKind::Fn {
                            target, mask: 0, ..
                        },
                    elems,
                    ..
                } if elems.is_empty() && literal.is_none() => {
                    let GcBarrier {
                        dest: callee,
                        object,
                        ..
                    } = rest.first()?
                    else {
                        return None;
                    };
                    if object != dest {
                        return None;
                    }
                    let worker = &bodies.iter().find(|w| w.entry == Some(*target))?.mir;
                    let index = workers
                        .iter()
                        .position(|w| std::ptr::eq(*w, worker))
                        .unwrap_or_else(|| {
                            workers.push(worker);
                            workers.len() - 1
                        });
                    private.extend([*dest, *callee]);
                    f.types[dest.index()] = MirTy::I64;
                    b.insts.push(Const {
                        dest: *dest,
                        c: MirConst::I64(index as i64),
                    });
                    literal = Some((*callee, *dest));
                    body = &rest[1..];
                    continue;
                }
                HostInvoke {
                    dest,
                    dest_hi: None,
                    native_id,
                    args,
                    ..
                } if *native_id as usize == common::host_native_id("thread_spawn")? => {
                    let (callee, index) = literal.take()?;
                    let [fun, input] = args.as_slice() else {
                        return None;
                    };
                    let [
                        MatchPayload {
                            dest: h,
                            scrutinee,
                            index: 0,
                        },
                    ] = rest
                    else {
                        return None;
                    };
                    let Terminator::JumpIfMatch {
                        scrutinee: s,
                        tag: 0,
                        payloads,
                        taken,
                        not_taken,
                    } = b.term.as_ref()?
                    else {
                        return None;
                    };
                    if *fun != callee
                        || dest != scrutinee
                        || dest != s
                        || payloads.as_slice() != [*h]
                        || taken == not_taken
                    {
                        return None;
                    }
                    public.insert(*input);
                    private.extend([*dest, *h]);
                    f.types[h.index()] = MirTy::I64;
                    f.types[dest.index()] = MirTy::Bool;
                    b.insts.push(direct(*h, "rf_start", &[index, *input]));
                    b.insts.push(direct(*dest, "rf_started", &[*h]));
                    op.start = Some((*taken, *h));
                    b.term = Some(Terminator::Br {
                        cond: *dest,
                        taken: *taken,
                        not_taken: *not_taken,
                    });
                    break;
                }
                HostInvoke {
                    dest,
                    dest_hi: Some(tag),
                    native_id,
                    args,
                    ..
                } if *native_id as usize == common::host_native_id("thread_join")? => {
                    let [h] = args.as_slice() else { return None };
                    op.joins.push(*h);
                    b.insts.push(direct(*tag, "rf_wait", &[*h]));
                    b.insts.push(direct(*dest, "rf_take", &[*h]));
                }
                ExternCall { sig, args, .. } if text => {
                    if matches!(sig.symbol.as_str(), "rf_exit" | "rf_report_panic") {
                        if !rest.iter().all(|i| matches!(i, Const { .. })) {
                            return None;
                        }
                        op.exits = true;
                    }
                    public.extend(args[3..].iter().copied());
                    b.insts.push(i.clone());
                }
                Cast { src, kind, to, .. }
                    if text
                        && matches!(
                            (kind, f.types[src.index()], to),
                            (MirCastKind::IntToFloat, MirTy::I64, MirTy::F64)
                                | (MirCastKind::RoundF32, MirTy::F64, MirTy::F64)
                                | (MirCastKind::FloatToInt, MirTy::F64, MirTy::I64)
                                | (MirCastKind::Word, MirTy::F64, MirTy::I64)
                                | (MirCastKind::Word, MirTy::I64, MirTy::F64)
                        ) =>
                {
                    public.insert(*src);
                    b.insts.push(i.clone());
                }
                Cast {
                    src,
                    kind: MirCastKind::Word,
                    to: MirTy::I64,
                    ..
                } if text && f.types[src.index()] == MirTy::Bool => {
                    public.insert(*src);
                    b.insts.push(i.clone());
                }
                Bin {
                    dest,
                    lhs,
                    rhs,
                    ty: MirTy::F64,
                    op: MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul | MirBinOp::Div,
                } if text
                    && [dest, lhs, rhs]
                        .iter()
                        .all(|v| f.types[v.index()] == MirTy::F64) =>
                {
                    public.extend(i.operands());
                    b.insts.push(i.clone());
                }
                Bin {
                    op: MirBinOp::Rem,
                    ty: MirTy::I64,
                    rhs,
                    ..
                } if text && (positive.contains(rhs) || guarded.contains(&(b.id, *rhs))) => {
                    public.extend(i.operands());
                    b.insts.push(i.clone());
                }
                Unary {
                    dest,
                    op: MirUnaryOp::Neg,
                    src,
                } if text
                    && f.types[src.index()] == MirTy::F64
                    && f.types[dest.index()] == MirTy::F64 =>
                {
                    public.insert(*src);
                    b.insts.push(i.clone());
                }
                Call { args, .. } if text => {
                    public.extend(args.iter().copied());
                    b.insts.push(i.clone());
                }
                _ if text
                    && matches!(
                        i,
                        Const {
                            c: MirConst::Bool(_) | MirConst::F64(_),
                            ..
                        } | Cmp {
                            ty: MirTy::F64,
                            op: MirCmpOp::Eq
                                | MirCmpOp::Ne
                                | MirCmpOp::Lt
                                | MirCmpOp::Le
                                | MirCmpOp::Gt
                                | MirCmpOp::Ge,
                            ..
                        } | Unary {
                            op: MirUnaryOp::Not,
                            ..
                        } | Phi {
                            ty: MirTy::Bool | MirTy::F64,
                            ..
                        } | Bin {
                            op: MirBinOp::BitAnd | MirBinOp::BitOr,
                            ty: MirTy::Bool | MirTy::F64,
                            ..
                        } | Bin {
                            op: MirBinOp::Add
                                | MirBinOp::Sub
                                | MirBinOp::Mul
                                | MirBinOp::Div
                                | MirBinOp::Shl
                                | MirBinOp::Shr,
                            ty: MirTy::I64,
                            ..
                        }
                    ) =>
                {
                    public.extend(i.operands());
                    b.insts.push(i.clone());
                }
                LoadStatic { .. } => {
                    let call = body.get(..4)?;
                    let ExternCall { sig, args, .. } = &call[3] else {
                        return None;
                    };
                    let pos = imports.iter().position(|name| *name == sig.symbol)? as u32;
                    binding(call, &sig.symbol, [0, 1 + 2 * pos, 2 + 2 * pos])?;
                    private.extend(args[..3].iter().copied());
                    public.extend(args[3..].iter().copied());
                    b.insts.extend_from_slice(call);
                    body = &body[4..];
                    continue;
                }
                _ if scalar(i)
                    || matches!(i, Cmp { ty: MirTy::I64, .. } | Phi { ty: MirTy::I64, .. }) =>
                {
                    public.extend(i.operands());
                    b.insts.push(i.clone());
                }
                _ => return None,
            }
            body = rest;
        }
        if literal.is_some() {
            return None;
        }
        let term = b.term.as_ref()?;
        if op.start.is_none() {
            public.extend(term.uses())
        }
        match term {
            Terminator::Jump { .. } | Terminator::Br { .. } => (),
            Terminator::Unreachable if op.exits => (),
            Terminator::Return {
                lo: Some(v),
                hi,
                more,
            } if (more.is_empty() || (helper && text && more.len() == f.ret_more_tys.len()))
                && (hi.is_none() || (helper && text && f.ret_hi_ty.is_some()))
                && (helper
                    || b.insts
                        .iter()
                        .any(|i| matches!(i,Const{dest,c:MirConst::I64(0)} if dest==v))) => {}
            _ => return None,
        }
        ops.push(op);
    }
    if (!text && workers.is_empty()) || !private.is_disjoint(&public) {
        return None;
    }
    balanced(f, &ops)?;
    Some(workers)
}

fn check_worker(worker: &MirFunc) -> Result<(), String> {
    let [arg] = worker.params.as_slice() else {
        return Err("expected one worker argument".into());
    };
    if worker.cleanup.is_some()
        || worker.types[arg.index()] != MirTy::I64
        || worker.ret_ty != Some(MirTy::I64)
        || worker.ret_hi_ty.is_some()
        || worker.blocks.len() != 1
        || !worker.blocks[0].insts.iter().all(scalar)
        || !matches!(worker.blocks[0].term,Some(Terminator::Return{lo:Some(_),hi:None,ref more}) if more.is_empty())
    {
        return Err("worker must be a straight-line int -> int expression using constants, bitwise &, |, ^ and wrapping add/sub/mul".into());
    }
    worker.verify()?;
    Ok(())
}

#[derive(Default)]
pub struct Startup {
    pub task_entry: Option<Label>,
    pub allow_blocks: bool,
    pub allow_children: bool,
    pub gnu_decimal: bool,
    pub sdl_owner: bool,
    pub vulkan_loader: bool,
    pub validation_callback: bool,
    pub buffers: buffers::Buffers,
    pub channels: BTreeSet<u32>,
    pub debug: common::ProgramDebug,
    pub groups: std::collections::BTreeMap<u32, BTreeSet<u32>>,
    pub vector_init: Option<MirFunc>,
    pub empty_vectors: BTreeSet<u32>,
    /// Element width in words, followed by the unboxed payload.
    pub tables: std::collections::BTreeMap<u32, (usize, Vec<u64>)>,
    pub text_tables: BTreeSet<u32>,
    pub literals: Vec<String>,
    pub text: std::collections::BTreeMap<u32, u32>,
    pub scalars: std::collections::BTreeMap<u32, u64>,
    pub registry: Registry,
    pub layouts: Vec<common::CStructLayout>,
}

pub struct PackageObject {
    pub children: bool,
    pub bytes: Vec<u8>,
    pub workers: usize,
    pub literals: Vec<String>,
    pub retry_output: bool,
    pub process_text: bool,
    pub metadata: bool,
    pub blocks: bool,
    pub directory: bool,
    pub wall_time: bool,
    pub string_hash: bool,
    pub float_text: bool,
    pub mkdir: bool,
    pub files: bool,
}
pub fn object(
    target: &str,
    mut main: MirFunc,
    bodies: &[NativeBody],
    imports: &[&str],
    slots: &[[u32; 3]],
    strings: &[String],
    startup: &Startup,
) -> Result<PackageObject, String> {
    use cranelift_module::Linkage;
    use cranelift_module::Module;
    let mut flags = cranelift_codegen::settings::builder();
    crate::stack_probes(&mut flags)?;
    crate::wide_returns(&mut flags)?;
    let mut module = bootstrap_native::configured_module(target, flags);
    let Some(deferred) = cleanup::normal_edges(&mut main) else {
        return Err("unsupported cleanup pad".into());
    };
    if !startup.channels.is_empty() && text::spawns(&main) {
        return Err("shared channels require scheduler-aware waits".into());
    }
    let text = text::uses_args(&main) || !text::spawns(&main);
    let tables = &startup.tables;
    let mut pool = text::Pool::new(
        startup,
        strings,
        imports,
        slots,
        crate::CAbi::of(module.isa()),
    );
    pool.sync_output = !text::spawns(&main) && target != "x86_64-pc-windows-gnu";
    let mut initializer = startup.vector_init.clone();
    if let Some(init) = &mut initializer {
        if text::spawns(init)
            || pool.prepare(init, bodies, &[], None).is_none()
            || pool.owns
            || specialize(init, bodies, &[], true, false).is_none()
        {
            return Err(format!("unsupported vector initializer: {}", pool.failure));
        }
        init.verify()?;
        init.verify_dominance()?;
    }
    if !startup.empty_vectors.is_empty() {
        if !text || text::spawns(&main) {
            return Err("unsupported shared static vector".into());
        }
        statics::lower(&mut main, &startup.empty_vectors)
            .ok_or("unsupported static vector mutation or element lifetime")?;
    }
    pool.linux_gnu_x64 = target == "x86_64-unknown-linux-gnu";
    pool.checked_index = !text::spawns(&main);
    if let Some(entry) = startup.task_entry {
        if !pool.checked_index || !pool.linux_gnu_x64 {
            return Err("task entry requires single-threaded Linux strict AOT".into());
        }
        // A second typed root, checked by the same ownership and native
        // lowering as every direct call. No captured values or host thunk.
        if pool.function(entry, vec![], vec![], bodies) != Some(text::Kind::Word) {
            return Err(format!("unsupported task entry: {}", pool.failure));
        }
    }
    if text {
        pool.prepare(&mut main, bodies, &[], None).ok_or_else(|| {
            format!(
                "unsupported argument, string or output lifetime in {}",
                pool.failure
            )
        })?;
    } else if !tables.is_empty()
        || !startup.scalars.is_empty()
        || !startup.text.is_empty()
        || imports.iter().any(|s| !matches!(*s, "getchar" | "putchar"))
    {
        return Err("unsupported scalar thread imports or startup".into());
    }
    let workers = specialize(&mut main, bodies, imports, text, false).ok_or(
        "expected direct spawn matches and exactly one join per successful handle on every path",
    )?;
    if deferred && !cleanup::ordinary(&main, &pool.ordinary) {
        return Err("unsupported unwinding defer".into());
    }
    if pool.owns && !cleanup::no_unwind(&main, &pool.fallible) {
        return Err("unsupported potentially unwinding operation in owning frame".into());
    }
    main.verify()?;
    main.verify_dominance()?;
    let mut symbols = imports.to_vec();
    if text {
        text::helpers(
            &mut module,
            target == "x86_64-pc-windows-gnu",
            pool.files && pool.process_text,
            pool.mkdir,
            pool.directory,
            pool.blocks,
            !startup.channels.is_empty(),
        )?;
        if pool.string_hash {
            define_string_hash(&mut module)?;
        }
        let mut app = bootstrap_native::Words {
            returns: &pool.returns,
            functions: Default::default(),
        };
        for (label, (_, _, body)) in &pool.functions {
            body.verify()?;
            body.verify_dominance()?;
            let mut sig = crate::impl_signature(&module, body, false);
            // Local strict calls carry float bits in word registers, as do
            // their scalar-vector lanes. Never change native extern signatures.
            for param in sig.params.iter_mut().chain(&mut sig.returns) {
                if param.value_type == cranelift_codegen::ir::types::F64 {
                    param.value_type = I64;
                }
            }
            let id = module
                .declare_function(
                    &format!("coil_bootstrap_rf_fn_{label}"),
                    Linkage::Local,
                    &sig,
                )
                .map_err(|e| e.to_string())?;
            app.functions.insert(*label, id);
        }
        for (label, (_, _, body)) in &pool.functions {
            bootstrap_native::emit_words(&mut module, body, app.functions[label], &app);
        }
        if let Some(entry) = startup.task_entry {
            let body = app.functions.get(&entry.0).ok_or("missing lowered task entry")?;
            define_task_entry(&mut module, *body)?;
        }
        for (name, body) in [("rf_main", Some(&main)), ("rf_init", initializer.as_ref())] {
            if let Some(body) = body {
                let sig = crate::impl_signature(&module, body, false);
                let id = module
                    .declare_function(&format!("coil_bootstrap_{name}"), Linkage::Export, &sig)
                    .map_err(|e| e.to_string())?;
                bootstrap_native::emit_words(&mut module, body, id, &app);
            }
        }
    }
    for (id, w) in workers.iter().enumerate() {
        let name = format!("rf_worker_{id}");
        if text {
            let body = pool
                .worker(w)
                .ok_or("expected a string worker concatenating one literal and its input")?;
            body.verify()?;
            bootstrap_native::emit_linked(
                &mut module,
                &body,
                &name,
                &["rf_literal", "coil_bootstrap_rf_concat"],
            );
        } else {
            check_worker(w)?;
            bootstrap_native::emit_linked(&mut module, w, &name, &[]);
        }
    }
    symbols.extend(["rf_start", "rf_started", "rf_wait", "rf_take"]);
    if !text {
        bootstrap_native::emit_linked(&mut module, &main, "rf_main", &symbols);
    }
    Ok(PackageObject {
        bytes: module.finish().emit().map_err(|e| e.to_string())?,
        workers: workers.len(),
        literals: pool.values,
        retry_output: pool.retry_output,
        process_text: pool.process_text,
        children: pool.children,
        metadata: pool.metadata,
        directory: pool.directory,
        wall_time: pool.wall_time,
        blocks: pool.blocks,
        string_hash: pool.string_hash,
        float_text: pool.float_text,
        mkdir: pool.mkdir,
        files: pool.files,
    })
}

pub fn empty_vector(f: &compiler::native_mir::MirFunc) -> bool {
    empty_kind(f, common::WORD_POINTER)
}
fn empty_kind(f: &MirFunc, kind: u8) -> bool {
    use compiler::native_mir::{MirAllocKind, MirInst::*, MirTy, Terminator};
    let [b] = f.blocks.as_slice() else {
        return false;
    };
    let [
        Alloc {
            dest,
            kind: MirAllocKind::Array,
            elems,
            kinds,
        },
        GcBarrier {
            object,
            dest: result,
            ..
        },
    ] = b.insts.as_slice()
    else {
        return false;
    };
    *kinds == common::PackedKinds::from(kind)
        && f.params.is_empty()
        && f.cleanup.is_none()
        && f.ret_ty == Some(MirTy::HeapRef)
        && dest == object
        && elems.is_empty()
        && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==result && more.is_empty())
}

// A private native function, using the target's standard call convention.
// Strict strings are NUL-free views. No ObjString header or cache is present.
fn define_string_hash(m: &mut cranelift_object::ObjectModule) -> Result<(), String> {
    use cranelift_codegen::ir::{AbiParam, InstBuilder};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_module::{Linkage, Module};
    let mut ctx = m.make_context();
    let sig = &mut ctx.func.signature;
    sig.returns.push(AbiParam::new(I64));
    let seed = m
        .declare_function("rf_hash_seed", Linkage::Import, sig)
        .map_err(|e| e.to_string())?;
    sig.params.push(AbiParam::new(I64));
    let len = m
        .declare_function("strlen", Linkage::Import, sig)
        .map_err(|e| e.to_string())?;
    let id = m
        .declare_function("coil_bootstrap_rf_hash", Linkage::Local, sig)
        .map_err(|e| e.to_string())?;
    let mut fbc = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let p = b.block_params(entry)[0];
    let len = m.declare_func_in_func(len, b.func);
    let seed = m.declare_func_in_func(seed, b.func);
    let call = b.ins().call(len, &[p]);
    let n = b.inst_results(call)[0];
    let call = b.ins().call(seed, &[]);
    let seed = b.inst_results(call)[0];
    let h = crate::emit_string_hash(&mut b, p, n, seed);
    b.ins().return_(&[h]);
    b.seal_all_blocks();
    b.finalize(m.target_config());
    m.define_function(id, &mut ctx).map_err(|e| e.to_string())
}

// makecontext calls void(void). Strict internal functions return a word
// even for unit. Discard it in a native ABI wrapper, never a C function cast.
fn define_task_entry(
    module: &mut cranelift_object::ObjectModule,
    body: cranelift_module::FuncId,
) -> Result<(), String> {
    use cranelift_codegen::ir::InstBuilder;
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_module::{Linkage, Module};
    let mut ctx = module.make_context();
    let id = module
        .declare_function("coil_task_entry", Linkage::Export, &ctx.func.signature)
        .map_err(|e| e.to_string())?;
    let mut fbc = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
    let entry = b.create_block();
    b.switch_to_block(entry);
    let callee = module.declare_func_in_func(body, b.func);
    b.ins().call(callee, &[]);
    b.ins().return_(&[]);
    b.seal_all_blocks();
    b.finalize(module.target_config());
    module.define_function(id, &mut ctx).map_err(|e| e.to_string())
}

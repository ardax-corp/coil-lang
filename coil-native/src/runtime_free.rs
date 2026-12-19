//! Closed, scalar AOT profile. Consume the ordinary frontend's typed MIR.
//! No dynamic dispatch, fallback imports or hidden runtime entry point.
use compiler::native_mir::{self, *};
use cranelift_codegen::ir::{
    Type,
    types::{I32, I64},
};

#[allow(dead_code)]
#[path = "../../machine/bootstrap_native.rs"]
mod bootstrap_native;

mod bootstrap_bytes {
    use super::*;
    pub fn abi(name: &str) -> (&'static [Type], Option<Type>) {
        match name {
            "getchar" => (&[], Some(I32)),
            "putchar" => (&[I32], Some(I32)),
            "rf_start" => (&[I64], Some(I64)),
            "rf_join" | "rf_failed" => (&[], Some(I64)),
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

// These imports have no dynamic binding. Keep the original static prefix
// in the three metadata positions skipped by the direct-call emitter.
fn direct(dest: ValueId, symbol: &str, prefix: &[ValueId], input: Option<ValueId>) -> MirInst {
    let mut args = prefix.to_vec();
    args.extend(input);
    MirInst::ExternCall {
        dest,
        args,
        sig: Box::new(MirExternSig {
            symbol: symbol.into(),
            params: vec![common::tag::INT; usize::from(input.is_some())],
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

// Scalarize exactly one handle. The only successor that owns it must
// immediately join. No other use, return, loop, or error payload is legal.
fn specialize<'a>(f: &mut MirFunc, bodies: &'a [NativeBody]) -> Option<&'a MirFunc> {
    use MirInst::*;
    let start_idx = f
        .blocks
        .iter()
        .position(|b| matches!(b.term, Some(Terminator::JumpIfMatch { .. })))?;
    let [entry, _, join, ..] = &mut f.blocks[start_idx..] else {
        return None;
    };
    let [
        Alloc {
            dest: fun,
            kind: MirAllocKind::Fn {
                target, mask: 0, ..
            },
            elems,
            ..
        },
        GcBarrier {
            dest: callee,
            object,
            ..
        },
        read @ ..,
        HostInvoke {
            dest: spawn,
            dest_hi: None,
            native_id,
            args,
            ..
        },
        MatchPayload {
            dest: h,
            scrutinee,
            index: 0,
        },
    ] = entry.insts.as_slice()
    else {
        return None;
    };
    let input = binding(read, "getchar", [0, 1, 2])?;
    let Terminator::JumpIfMatch {
        scrutinee: s,
        tag: 0,
        payloads,
        taken,
        not_taken,
    } = entry.term.as_ref()?
    else {
        return None;
    };
    if !elems.is_empty()
        || object != fun
        || args.as_slice() != [*callee, input]
        || common::host_native_id("thread_spawn")? != *native_id as usize
        || spawn != s
        || spawn != scrutinee
        || payloads.as_slice() != [*h]
        || *taken != join.id
        || not_taken.index() != start_idx + 1
    {
        return None;
    }
    let HostInvoke {
        dest,
        dest_hi: Some(tag),
        native_id,
        args,
        ..
    } = join.insts.first()?
    else {
        return None;
    };
    if args.as_slice() != [*h] || common::host_native_id("thread_join")? != *native_id as usize {
        return None;
    }
    let worker = &bodies.iter().find(|b| b.entry == Some(*target))?.mir;
    let ExternCall { args: prefix, .. } = read.last()? else {
        return None;
    };
    let start = direct(*spawn, "rf_start", prefix, Some(input));
    let calls = [
        direct(*dest, "rf_join", prefix, None),
        direct(*tag, "rf_failed", prefix, None),
    ];
    let forbidden = [*fun, *callee, *h, *spawn, prefix[0], prefix[1], prefix[2]];
    f.types[spawn.index()] = MirTy::Bool;
    entry.term = Some(Terminator::Br {
        cond: *spawn,
        taken: *taken,
        not_taken: *not_taken,
    });
    entry.insts = read.iter().cloned().chain([start]).collect();
    join.insts.splice(..1, calls);
    // A scalar loop may re-enter the spawn site after join. No edge
    // other than the successful spawn may enter the join block.
    let join_id = join.id;
    let mut writes = 0;
    for (idx, b) in f.blocks.iter().enumerate() {
        if idx == start_idx {
            continue;
        }
        let term = b.term.as_ref()?;
        if term.successors().any(|id| id == join_id) || term.uses().any(|v| forbidden.contains(&v))
        {
            return None;
        }
        match term {
            Terminator::Jump { .. } | Terminator::Br { .. } => (),
            Terminator::Return {
                lo: Some(v),
                hi: None,
                more,
            } if more.is_empty()
                && matches!(b.insts.last(),Some(Const{dest,c:MirConst::I64(0)}) if dest==v) => {}
            _ => return None,
        }
        let mut body = &b.insts[if b.id == join_id { 2 } else { 0 }..];
        while let Some((i, rest)) = body.split_first() {
            if matches!(i, LoadStatic { .. }) {
                binding(body.get(..4)?, "putchar", [0, 3, 4])?;
                let ExternCall { args, .. } = &body[3] else {
                    return None;
                };
                if forbidden.contains(&args[3]) {
                    return None;
                }
                writes += 1;
                body = &body[4..];
            } else {
                if (!scalar(i)
                    && !matches!(i, Cmp { ty: MirTy::I64, .. } | Phi { ty: MirTy::I64, .. }))
                    || i.operands().iter().any(|v| forbidden.contains(v))
                {
                    return None;
                }
                body = rest;
            }
        }
    }
    if writes != 1 {
        return None;
    }
    Some(worker)
}

pub fn object(target: &str, mut main: MirFunc, bodies: &[NativeBody]) -> Result<Vec<u8>, String> {
    let worker = specialize(&mut main, bodies).ok_or(
        "expected a direct spawn(worker, getchar()), immediate join and scalar Result matches feeding putchar",
    )?;
    let [arg] = worker.params.as_slice() else {
        return Err("expected one worker argument".into());
    };
    if worker.types[arg.index()] != MirTy::I64
        || worker.ret_ty != Some(MirTy::I64)
        || worker.ret_hi_ty.is_some()
        || worker.blocks.len() != 1
        || !worker.blocks[0].insts.iter().all(scalar)
        || !matches!(worker.blocks[0].term,Some(Terminator::Return{lo:Some(_),hi:None,ref more}) if more.is_empty())
    {
        return Err("worker must be a straight-line int -> int expression using constants, bitwise &, |, ^ and wrapping add/sub/mul".into());
    }
    worker.verify()?;
    main.verify()?;
    main.verify_dominance()?;
    let mut module = bootstrap_native::module(target);
    bootstrap_native::emit_linked(&mut module, worker, "rf_worker", &[]);
    bootstrap_native::emit_linked(
        &mut module,
        &main,
        "rf_main",
        &["getchar", "putchar", "rf_start", "rf_join", "rf_failed"],
    );
    module.finish().emit().map_err(|e| e.to_string())
}

//! Resolve compiler-generated, closed dictionaries before codegen.
//! Keep the original writer's control flow, including its retry and error edges.
use super::*;

fn uses(f: &MirFunc, v: ValueId) -> usize {
    f.blocks
        .iter()
        .flat_map(|b| {
            b.insts
                .iter()
                .flat_map(|i| i.operands())
                .chain(b.term.iter().flat_map(|t| t.uses()))
        })
        .filter(|x| *x == v)
        .count()
}

pub(super) fn resolve(f: &mut MirFunc, bodies: &[NativeBody]) -> Option<BTreeMap<ValueId, Kind>> {
    let mut calls = BTreeMap::new();
    let mut changed = false;
    for n in 0..f.blocks.len() {
        let b = &f.blocks[n];
        let [
            prefix @ ..,
            LoadStatic { dest: prior, slot },
            Const {
                dest: zero,
                c: MirConst::I64(0),
            },
            Cmp {
                dest: test,
                op: MirCmpOp::Eq,
                lhs,
                rhs,
                ..
            },
        ] = b.insts.as_slice()
        else {
            continue;
        };
        let Some(Terminator::Br {
            cond,
            taken,
            not_taken,
        }) = b.term
        else {
            continue;
        };
        let init = &f.blocks[taken.index()];
        let hit = &f.blocks[not_taken.index()];
        if !matches!(init.insts.first(), Some(CodePtr { .. })) {
            continue;
        }
        let [
            methods @ ..,
            Const {
                dest: key,
                c: MirConst::I64(_),
            },
            Alloc {
                dest: obj,
                kind: MirAllocKind::Enum { tag: u32::MAX },
                elems,
                ..
            },
            GcBarrier {
                dest: table,
                object,
                ..
            },
            StoreStatic {
                dest: sink,
                slot: set,
                value,
            },
        ] = init.insts.as_slice()
        else {
            return None;
        };
        let Some(Terminator::Jump { dest: join }) = init.term else {
            return None;
        };
        let merge = &f.blocks[join.index()];
        let [
            Phi {
                dest: dict,
                args: edges,
                ..
            },
            tail @ ..,
        ] = merge.insts.as_slice()
        else {
            return None;
        };
        // A closed unary method may already have a direct call target.
        // Erase only the redundant dictionary operand when the selected
        // method and the native body agree on the complete unary ABI.
        let direct = matches!((methods, tail),
        (
            [CodePtr { target, .. }],
            [
                Call {
                    target: callee,
                    dest_hi: None,
                    dest_more,
                    args,
                    ..
                },
                ..,
            ],
        ) if callee == target
            && dest_more.is_empty()
            && args.len() == 2
            && args[1] == *dict
            && args[0] != *dict
            && bodies.iter().any(|b| {
                b.entry == Some(*target)
                    && b.mir.params.len() == 1
                    && b.mir.ret_hi_ty.is_none()
                    && b.mir.ret_more_tys.is_empty()
            }));
        if prior != lhs
            || rhs != zero
            || *test != cond
            || slot != set
            || value != table
            || object != obj
            || elems.len() != methods.len() + 1
            || elems.last() != Some(key)
            || !methods
                .iter()
                .zip(elems)
                .all(|(i, v)| matches!(i,CodePtr{dest,..} if dest==v) && uses(f, *v) == 1)
            || uses(f, *key) != 1
            || uses(f, *table) != 2
            || uses(f, *obj) != 1
            || !hit.insts.is_empty()
            || !matches!(hit.term,Some(Terminator::Jump{dest}) if dest==join)
            || edges.len() != 2
            || !edges.contains(&(taken, *table))
            || !edges.contains(&(not_taken, *prior))
            || uses(f, *prior) != 2
            || uses(f, *dict) != 1
            || uses(f, *sink) != 0
            || uses(f, *test) != 1
            || uses(f, *zero) != 1
            || [taken, not_taken].iter().any(|id| {
                f.blocks
                    .iter()
                    .filter(|p| p.term.as_ref().is_some_and(|t| t.targets(*id)))
                    .count()
                    != 1
            })
        {
            return None;
        }
        let keep = prefix.len();
        if direct {
            let m = &mut f.blocks[join.index()];
            m.insts.remove(0);
            let Call { args, .. } = &mut m.insts[0] else {
                return None;
            };
            args.truncate(1);
        } else {
            let [
                Const {
                    dest: tag,
                    c: MirConst::I64(abi),
                },
                Call {
                    dest,
                    dest_hi,
                    args,
                    ..
                },
                ..,
            ] = tail
            else {
                return None;
            };
            if uses(f, *tag) != 1 || args.get(2..)? != [*dict, *tag] || args[..2].contains(dict) {
                return None;
            }
            let kind = match (methods, dest_hi) {
                (
                    [
                        _,
                        CodePtr { target: wait, .. },
                        CodePtr { target: write, .. },
                        _,
                    ],
                    Some(_),
                ) => Kind::Output(*abi, *wait, *write),
                ([CodePtr { target, .. }, ..], None) => Kind::Method(*abi, *target),
                _ => return None,
            };
            calls.insert(*dest, kind);

            let m = &mut f.blocks[join.index()];
            m.insts.drain(..2);
            let Call { args, .. } = &mut m.insts[0] else {
                return None;
            };
            args.truncate(2);
        }
        changed = true;
        f.blocks[n].insts.truncate(keep);
        // Both cache paths now yield the same statically selected methods.
        f.blocks[taken.index()].insts.clear();
        f.blocks[n].insts.push(Const {
            dest: cond,
            c: MirConst::Bool(false),
        });
    }
    if changed {
        native_mir::sccp(f);
        f.verify().ok()?;
        f.verify_dominance().ok()?;
    }
    Some(calls)
}

// Only the two direct, typed host delegates may back these slots. A custom
// implementation, dictionary escape or a live ABI panic edge fails closed.
pub(super) fn writer(f: &mut MirFunc, kind: Kind, bodies: &[NativeBody]) -> Option<()> {
    let Kind::Output(abi, wait, write) = kind else {
        return None;
    };
    let [_, _, dict, tag] = f.params[..] else {
        return None;
    };
    if f.cleanup.is_some()
        || f.types[tag.index()] != MirTy::I64
        || f.ret_ty != Some(MirTy::I64)
        || f.ret_hi_ty != Some(MirTy::I64)
        || f.blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i, Call { .. } | HostInvoke { .. }))
    {
        return None;
    }
    f.params.truncate(2);
    f.blocks[f.entry.index()].insts.insert(
        0,
        Const {
            dest: tag,
            c: MirConst::I64(abi),
        },
    );
    native_mir::sccp(f);
    let mut errors = BTreeMap::new();
    for n in 0..f.blocks.len() {
        let b = &f.blocks[n];
        let [
            ProductLoad {
                dest: method,
                object,
                slot,
            },
            CallIndirect {
                dest,
                callee,
                args,
                dicts: 0,
                pair: None,
            },
            tail @ ..,
        ] = b.insts.as_slice()
        else {
            continue;
        };
        if *object != dict
            || method != callee
            || uses(f, *method) != 1
            || args.last() != Some(&dict)
        {
            return None;
        }
        let (label, name) = match slot {
            1 => (wait, "await_writable"),
            2 => (write, "write_from"),
            _ => return None,
        };
        let target = &bodies.iter().find(|w| w.entry == Some(label))?.mir;
        let method_label = delegate(target)?;
        let target = &bodies.iter().find(|w| w.entry == Some(method_label))?.mir;
        let [body] = target.blocks.as_slice() else {
            return None;
        };
        let [
            invoke @ HostInvoke {
                dest: lo,
                dest_hi: hi,
                args: inputs,
                ..
            },
        ] = body.insts.as_slice()
        else {
            return None;
        };
        if target.cleanup.is_some()
            || !host(invoke, name)
            || inputs != &target.params
            || inputs.len() + 1 != args.len()
            || !matches!(&body.term,Some(Terminator::Return{lo:Some(v),hi:h,more}) if v==lo && hi==h && more.is_empty())
        {
            return None;
        }
        let mut op = invoke.clone();
        let HostInvoke {
            dest: result,
            dest_hi,
            args: actual,
            ..
        } = &mut op
        else {
            return None;
        };
        *actual = args[..args.len() - 1].to_vec();
        if *slot == 1 {
            let [
                Unary {
                    src,
                    dest: test,
                    op: MirUnaryOp::Not,
                },
            ] = tail
            else {
                return None;
            };
            let Some(Terminator::Br {
                cond, not_taken, ..
            }) = b.term
            else {
                return None;
            };
            if hi.is_some()
                || src != dest
                || cond != *test
                || uses(f, *dest) != 2
                || !error_return(&f.blocks[not_taken.index()], *dest)
            {
                return None;
            }
            *result = *dest;
            f.blocks[n].insts.splice(..2, [op]);
        } else {
            let [
                MatchPayload {
                    dest: count,
                    scrutinee,
                    index: 0,
                },
            ] = tail
            else {
                return None;
            };
            let Some(Terminator::JumpIfMatch {
                scrutinee: v,
                tag: 0,
                payloads,
                taken,
                not_taken,
            }) = &b.term
            else {
                return None;
            };
            if hi.is_none()
                || dest != v
                || dest != scrutinee
                || *payloads != [*count]
                || uses(f, *dest) != 3
            {
                return None;
            }
            let [
                MatchPayload {
                    dest: err,
                    scrutinee: e,
                    index: 0,
                },
            ] = f.blocks[not_taken.index()].insts.as_slice()
            else {
                return None;
            };
            let Some(Terminator::JumpIfMatch {
                scrutinee,
                tag: 0,
                payloads,
                not_taken: failure,
                ..
            }) = &f.blocks[not_taken.index()].term
            else {
                return None;
            };
            if e != dest
                || err != scrutinee
                || !payloads.is_empty()
                || uses(f, *err) != 2
                || !error_return(&f.blocks[failure.index()], *err)
            {
                return None;
            }
            errors.insert(*not_taken, (*err, *count));
            *result = *count;
            let failed = fresh(&mut f.types);
            *dest_hi = Some(failed);
            let mut out = vec![op];
            let zero = constant(&mut f.types, &mut out, 0);
            let cond = fresh(&mut f.types);
            f.types[cond.index()] = MirTy::Bool;
            out.push(Cmp {
                dest: cond,
                op: MirCmpOp::Eq,
                ty: MirTy::I64,
                lhs: failed,
                rhs: zero,
            });
            f.blocks[n].term = Some(Terminator::Br {
                cond,
                taken: *taken,
                not_taken: *not_taken,
            });
            f.blocks[n].insts = out;
        }
    }
    for (id, (err, count)) in errors {
        f.blocks[id.index()].insts = vec![Cast {
            dest: err,
            src: count,
            kind: MirCastKind::Word,
            to: MirTy::HeapRef,
        }];
    }
    if uses(f, dict) != 0 {
        return None;
    }
    Some(())
}

// Verify both branches of the compiler's pair-to-box adapter. The indirect
// caller immediately projects the box, so preserve the two original lanes.
fn delegate(g: &MirFunc) -> Option<Label> {
    if g.cleanup.is_some() {
        return None;
    }
    let b = g.blocks.get(g.entry.index())?;
    let [
        Call {
            dest,
            dest_hi,
            dest_more,
            target,
            args,
        },
        rest @ ..,
    ] = b.insts.as_slice()
    else {
        return None;
    };
    if *args != g.params || !dest_more.is_empty() {
        return None;
    }
    let Some(hi) = dest_hi else {
        return (rest.is_empty() && returns(b, *dest)).then_some(*target);
    };
    let [
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        Cmp {
            op: MirCmpOp::Eq,
            dest: ok,
            lhs,
            rhs,
            ..
        },
    ] = rest
    else {
        return None;
    };
    let Some(Terminator::Br {
        cond,
        taken,
        not_taken,
    }) = b.term
    else {
        return None;
    };
    if hi != lhs || z != rhs || *ok != cond {
        return None;
    }
    let success = &g.blocks[taken.index()];
    let error = &g.blocks[not_taken.index()];
    let [
        Cast {
            dest: ptr,
            src,
            kind: MirCastKind::Word,
            to: MirTy::HeapRef,
        },
        bad @ ..,
    ] = error.insts.as_slice()
    else {
        return None;
    };
    let (a, x) = boxed::plain_box(&success.insts, 0)?;
    let (b, y) = boxed::plain_box(bad, 1)?;
    let Some(Terminator::Jump { dest: join }) = success.term else {
        return None;
    };
    let merge = &g.blocks[join.index()];
    let [
        Phi {
            dest: result, args, ..
        },
    ] = merge.insts.as_slice()
    else {
        return None;
    };
    (*src == *dest
        && x == *dest
        && y == *ptr
        && matches!(error.term,Some(Terminator::Jump{dest}) if dest==join)
        && args.len() == 2
        && args.contains(&(taken, a))
        && args.contains(&(not_taken, b))
        && returns(merge, *result))
    .then_some(*target)
}

// Opaque failures may be tail-forwarded. They are never exposed to code
// which inspects a managed IoError payload.
pub(super) fn forwarded(f: &MirFunc) -> BTreeMap<ValueId, ValueId> {
    let mut result = BTreeMap::new();
    for b in &f.blocks {
        let [
            ..,
            Call {
                dest,
                dest_hi: Some(hi),
                ..
            },
            Const {
                dest: zero,
                c: MirConst::I64(0),
            },
            Cmp {
                dest: test,
                lhs,
                rhs,
                op: MirCmpOp::Eq,
                ..
            },
        ] = b.insts.as_slice()
        else {
            continue;
        };
        let Some(Terminator::Br {
            cond, not_taken, ..
        }) = b.term
        else {
            continue;
        };
        let fail = &f.blocks[not_taken.index()];
        if let [
            Const {
                dest: tag,
                c: MirConst::I64(1),
            },
        ] = fail.insts.as_slice()
            && cond == *test
            && lhs == hi
            && rhs == zero
            && matches!(&fail.term,Some(Terminator::Return{lo:Some(v),hi:Some(t),more}) if v==dest && tag==t && more.is_empty())
        {
            result.insert(*dest, *tag);
        }
    }
    result
}

// A compressed status may only cross the original error edge as Err.
// Reading the enum payload would require constructing a real IoError.
fn error_return(b: &MirBlock, error: ValueId) -> bool {
    let [
        Cast {
            src,
            dest,
            kind: MirCastKind::Word,
            to: MirTy::I64,
        },
        Const {
            dest: tag,
            c: MirConst::I64(1),
        },
    ] = b.insts.as_slice()
    else {
        return false;
    };
    *src == error
        && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:Some(t),more}) if v==dest && t==tag && more.is_empty())
}

// A closed dictionary whose consumer only calls its first method. The
// dictionary is never exposed as a value. Fold the ABI guard with the
// caller's exact descriptor, then recheck all uses and the typed target.
pub(super) fn specialize_method(
    f: &mut MirFunc,
    abi: i64,
    method: Label,
    bodies: &[NativeBody],
) -> Option<()> {
    let [receiver, hay, dict, tag] = f.params[..] else {
        return None;
    };
    if f.cleanup.is_some()
        || f.ty(dict) != MirTy::HeapRef
        || f.ty(receiver) != MirTy::I64
        || f.ty(hay) != MirTy::HeapRef
        || f.ty(tag) != MirTy::I64
        || f.ret_ty != Some(MirTy::HeapRef)
        || f.ret_hi_ty.is_some()
    {
        return None;
    }
    f.params.truncate(3);
    f.blocks[f.entry.index()].insts.insert(
        0,
        Const {
            dest: tag,
            c: MirConst::I64(abi),
        },
    );
    native_mir::sccp(f);
    native_mir::destprop(f);
    let g = &bodies.iter().find(|w| w.entry == Some(method))?.mir;
    // The dictionary word is a hidden operand, not a fourth method
    // parameter. Check the typed entry before replacing the call.
    let [pat, input, from] = g.params[..] else {
        return None;
    };
    if g.ty(pat) != MirTy::HeapRef
        || g.ty(input) != MirTy::HeapRef
        || g.ty(from) != MirTy::I64
        || g.ret_hi_ty.is_some()
        || !g.ret_more_tys.is_empty()
        || uses(f, dict) != 2
        || uses(f, receiver) != 1
    {
        return None;
    }
    for n in 0..f.blocks.len() {
        let b = &f.blocks[n];
        let [
            ProductLoad {
                dest: ptr,
                object,
                slot: 0,
            },
            CallIndirect {
                dest,
                callee,
                args,
                dicts: 0,
                pair: None,
            },
            ..,
        ] = b.insts.as_slice()
        else {
            continue;
        };
        if g.ret_ty != Some(f.ty(*dest))
            || *object != dict
            || ptr != callee
            || uses(f, *ptr) != 1
            || args.len() != 4
            || args[0] != receiver
            || args[1] != hay
            || f.ty(args[2]) != MirTy::I64
            || args[3] != dict
        {
            return None;
        }
        let call = Call {
            dest: *dest,
            target: method,
            args: args[..3].to_vec(),
            dest_hi: None,
            dest_more: vec![],
        };
        f.types[receiver.index()] = MirTy::HeapRef;
        f.params.truncate(2);
        f.blocks[n].insts.splice(..2, [call]);
        f.verify().ok()?;
        f.verify_dominance().ok()?;
        return Some(());
    }
    None
}

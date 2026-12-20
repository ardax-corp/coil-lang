//! Native 64-bit text profile. Borrow argv and literals for the process lifetime.
//! A join transfers exactly one allocation to its unique success edge.
use super::*;
use MirInst::*;
use cranelift_object::ObjectModule;
use std::string::String as Text;

pub(super) struct Pool<'a> {
    pub strings: &'a [Text],
    pub values: Vec<Text>,
}
fn host(i: &MirInst, name: &str) -> bool {
    matches!(i,HostInvoke{native_id,..} if Some(*native_id as usize)==common::host_native_id(name))
}
pub(super) fn uses_args(f: &MirFunc) -> bool {
    f.blocks
        .iter()
        .any(|b| b.insts.iter().any(|i| host(i, "env_args")))
}
fn fresh(types: &mut Vec<MirTy>) -> ValueId {
    let v = ValueId(types.len() as u32);
    types.push(MirTy::I64);
    v
}
fn constant(types: &mut Vec<MirTy>, out: &mut Vec<MirInst>, n: i64) -> ValueId {
    let dest = fresh(types);
    out.push(Const {
        dest,
        c: MirConst::I64(n),
    });
    dest
}
fn returns(b: &MirBlock, v: ValueId) -> bool {
    matches!(b.term,Some(Terminator::Return{lo:Some(x),hi:None,ref more}) if more.is_empty() && x==v)
}
impl Pool<'_> {
    fn literal(
        &mut self,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
        dest: ValueId,
        idx: u32,
    ) -> Option<()> {
        let s = self.strings.get(idx as usize)?;
        if s.contains('\0') {
            return None;
        }
        let i = constant(types, out, self.values.len() as i64);
        self.values.push(s.clone());
        out.push(direct(dest, "rf_literal", &[i]));
        Some(())
    }
    pub(super) fn worker(&mut self, f: &MirFunc) -> Option<MirFunc> {
        let [arg] = f.params.as_slice() else {
            return None;
        };
        let [b] = f.blocks.as_slice() else {
            return None;
        };
        let [
            String { dest: lit, idx },
            HostInvoke {
                dest,
                dest_hi: None,
                native_id: common::STRING_CONCAT_ID,
                args,
                ..
            },
        ] = b.insts.as_slice()
        else {
            return None;
        };
        if f.types[arg.index()] != MirTy::HeapRef
            || f.ret_ty != Some(MirTy::HeapRef)
            || !returns(b, *dest)
            || !(args.as_slice() == [*lit, *arg] || args.as_slice() == [*arg, *lit])
        {
            return None;
        }
        let mut w = f.clone();
        w.types.fill(MirTy::I64);
        w.ret_ty = Some(MirTy::I64);
        let out = &mut w.blocks[0].insts;
        out.clear();
        self.literal(&mut w.types, out, *lit, *idx)?;
        out.push(direct(*dest, "coil_bootstrap_rf_concat", args));
        Some(w)
    }

    pub(super) fn prepare(&mut self, f: &mut MirFunc, bodies: &[NativeBody]) -> Option<()> {
        let mut uses = vec![0; f.types.len()];
        let mut preds = vec![0; f.blocks.len()];
        for b in &f.blocks {
            let term = b.term.as_ref()?;
            for v in b.insts.iter().flat_map(|i| i.operands()).chain(term.uses()) {
                uses[v.index()] += 1;
            }
            for t in term.successors() {
                preds[t.index()] += 1;
            }
        }
        let mut borrowed = BTreeSet::new();
        let mut arrays = BTreeSet::new();
        let mut successes = std::collections::BTreeMap::new();
        for (bid, b) in f.blocks.iter_mut().enumerate() {
            let old = std::mem::take(&mut b.insts);
            let mut body = &old[..];
            let out = &mut b.insts;
            let mut owned = None;
            if let Some((v, join)) = successes.remove(&BlockId(bid as u32)) {
                let [
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    },
                    next,
                    ..,
                ] = body
                else {
                    return None;
                };
                if *src != v {
                    return None;
                }
                if join {
                    if !host(next, "to_bytes") || uses[dest.index()] != 1 {
                        return None;
                    }
                    owned = Some(*dest);
                    out.push(Bin {
                        dest: *dest,
                        op: MirBinOp::BitOr,
                        ty: MirTy::I64,
                        lhs: v,
                        rhs: v,
                    });
                } else {
                    arrays.insert(*dest);
                    out.push(direct(*dest, "rf_count", &[v]));
                }
                body = &body[1..];
            }
            while let Some((i, rest)) = body.split_first() {
                match i {
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        layout: 2,
                        args,
                        ..
                    } if host(i, "env_args") || host(i, "thread_join") => {
                        let join = host(i, "thread_join");
                        f.types[dest.index()] = MirTy::I64;
                        let [
                            Const {
                                dest: one,
                                c: MirConst::I64(1),
                            },
                            Bin {
                                dest: bit,
                                op: MirBinOp::BitAnd,
                                lhs,
                                rhs,
                                ..
                            },
                            Const {
                                dest: zero,
                                c: MirConst::I64(0),
                            },
                            Cmp {
                                dest: test,
                                op: MirCmpOp::Ne,
                                lhs: x,
                                rhs: y,
                                ..
                            },
                        ] = rest
                        else {
                            return None;
                        };
                        let Terminator::Br {
                            cond, not_taken, ..
                        } = b.term.as_ref()?
                        else {
                            return None;
                        };
                        if uses[dest.index()] != 2
                            || (lhs, rhs, x, y, cond) != (dest, one, bit, zero, test)
                            || preds[not_taken.index()] != 1
                        {
                            return None;
                        }
                        successes.insert(*not_taken, (*dest, join));
                        if join {
                            let mut wait = i.clone();
                            if let HostInvoke { dest_hi, .. } = &mut wait {
                                *dest_hi = Some(fresh(&mut f.types));
                            }
                            out.push(wait);
                        } else if args.is_empty() {
                            out.push(Const {
                                dest: *dest,
                                c: MirConst::I64(0),
                            });
                        } else {
                            return None;
                        }
                    }
                    ArrayLen { dest, array } if arrays.contains(array) => {
                        out.push(direct(*dest, "rf_count", &[*array]))
                    }
                    Index {
                        dest, array, index, ..
                    } if arrays.contains(array) => {
                        borrowed.insert(*dest);
                        out.push(direct(*dest, "rf_arg", &[*index]));
                    }
                    String { dest, idx } => {
                        borrowed.insert(*dest);
                        self.literal(&mut f.types, out, *dest, *idx)?;
                    }
                    Call {
                        dest,
                        target,
                        args,
                        dest_hi: None,
                        dest_more,
                    } if args.is_empty() && dest_more.is_empty() => {
                        let fun = &bodies.iter().find(|w| w.entry == Some(*target))?.mir;
                        let [block] = fun.blocks.as_slice() else {
                            return None;
                        };
                        let [String { dest: v, idx }] = block.insts.as_slice() else {
                            return None;
                        };
                        if !returns(block, *v) || !fun.params.is_empty() {
                            return None;
                        }
                        borrowed.insert(*dest);
                        self.literal(&mut f.types, out, *dest, *idx)?;
                    }
                    StrEq {
                        dest,
                        lhs,
                        rhs,
                        ne: false,
                        strings: true,
                    } if borrowed.contains(lhs) && borrowed.contains(rhs) => {
                        out.push(direct(*dest, "rf_equal", &[*lhs, *rhs]))
                    }
                    Phi {
                        dest,
                        ty: MirTy::HeapRef,
                        args,
                    } if args.iter().all(|(_, v)| borrowed.contains(v)) => {
                        borrowed.insert(*dest);
                        out.push(Phi {
                            dest: *dest,
                            ty: MirTy::I64,
                            args: args.clone(),
                        });
                    }
                    HostInvoke { dest, args, .. } if host(i, "to_bytes") => {
                        let [s] = args.as_slice() else { return None };
                        let [
                            Cow {
                                dest: copy,
                                src,
                                field: None,
                                ..
                            },
                            GcBarrier {
                                dest: buf, object, ..
                            },
                            HostInvoke {
                                dest: fd,
                                args: empty,
                                ..
                            },
                            HostInvoke {
                                dest: n,
                                dest_hi: Some(tag),
                                args: write,
                                ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if !host(&rest[2], "stdout")
                            || !host(&rest[3], "write")
                            || !empty.is_empty()
                            || src != dest
                            || object != copy
                            || write.as_slice() != [*fd, *buf]
                            || [dest, copy, buf, fd].iter().any(|v| uses[v.index()] != 1)
                            || uses[n.index()] != 0
                            || uses[tag.index()] != 0
                        {
                            return None;
                        }
                        let take = match owned.take() {
                            Some(v) if v == *s => true,
                            None if borrowed.contains(s) => false,
                            _ => return None,
                        };
                        let flag = constant(&mut f.types, out, i64::from(take));
                        out.push(direct(*n, "coil_bootstrap_rf_output", &[*s, flag]));
                        body = tail;
                        continue;
                    }
                    HostInvoke { dest, args, .. } if host(i, "env_exit") && args.len() == 1 => {
                        out.push(direct(*dest, "rf_exit", args))
                    }
                    HostInvoke { args, .. }
                        if host(i, "thread_spawn") && borrowed.contains(args.get(1)?) =>
                    {
                        out.push(i.clone())
                    }
                    ExternCall { .. } | LoadStatic { .. } => return None,
                    HostInvoke { .. } if !scalar(i) => return None,
                    _ => out.push(i.clone()),
                }
                body = rest;
            }
            if owned.is_some() {
                return None;
            }
        }
        for t in &mut f.types {
            if *t == MirTy::HeapRef {
                *t = MirTy::I64;
            }
        }
        successes.is_empty().then_some(())
    }
}

pub(super) fn helpers(module: &mut ObjectModule, windows: bool) -> Result<(), Text> {
    native_mir::start_native_capture();
    let mut p = compiler::Pipeline::new();
    p.grant_libc();
    p.set_memory(common::MemoryStrategy::NoFree);
    p.set_opt_level(compiler::OptLevel::None);
    p.set_keep_fns_in(Some(std::sync::Arc::new(|s: &str| {
        s.ends_with("<input>.coil")
    })));
    let (provider, alloc, free) = if windows {
        (
            include_str!("../../../machine/src/memory/bytes_windows64.coil"),
            &["GetProcessHeap", "HeapAlloc"][..],
            &["GetProcessHeap", "HeapFree"][..],
        )
    } else {
        (
            include_str!("../../../machine/src/memory/bytes_unix64.coil"),
            &["malloc"][..],
            &["free"][..],
        )
    };
    let compiled = p.compile_src(&format!("{}\n{provider}", include_str!("strings.coil")));
    let bodies = native_mir::take_native_capture();
    compiled.map_err(|e| format!("text provider: {e:?}"))?;
    for (name, imports) in [
        ("system_alloc", alloc),
        ("system_free", free),
        ("rf_drop", &["strlen", "coil_bootstrap_system_free"]),
        (
            "rf_concat",
            &["strlen", "memcpy", "coil_bootstrap_system_alloc"],
        ),
        (
            "rf_output",
            &[
                "strlen",
                "memcpy",
                "rf_write",
                "coil_bootstrap_system_alloc",
                "coil_bootstrap_system_free",
                "coil_bootstrap_rf_drop",
            ],
        ),
    ] {
        let b = bodies
            .iter()
            .find(|b| b.name == name)
            .ok_or_else(|| format!("missing {name}"))?;
        bootstrap_native::emit_linked(module, &b.mir, name, imports);
    }
    Ok(())
}

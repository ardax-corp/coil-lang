//! A synchronous file capability never crosses the public ABI. Keep the
//! source retry loop, including WouldBlock, and both close paths in MIR.
use super::*;

impl Pool<'_> {
    pub(super) fn file_body(
        &mut self,
        f: &mut MirFunc,
        bodies: &[NativeBody],
        params: &[Kind],
    ) -> Option<()> {
        if f.cleanup.is_some() || !f.ret_more_tys.is_empty() || f.entry.index() != 0 {
            return None;
        }
        let stream = matches!(params.first(), Some(Kind::Output(..)));
        let reading = params == [Kind::Text];
        let owns = reading || params == [Kind::Text, Kind::Bytes];
        let result_slot = reading.then(|| {
            let p = fresh(&mut f.types);
            f.params.push(p);
            p
        });
        let mut read_result = None;
        let mut fd = BTreeSet::new();
        let mut bytes = BTreeSet::new();
        let mut modes = BTreeMap::new();
        let mut open = None;
        let mut acquire = None;
        let mut close = BTreeSet::new();
        let mut failures = BTreeSet::new();
        let mut handles = BTreeSet::new();
        let mut tags = BTreeSet::new();
        let len = fresh(&mut f.types);
        if !owns {
            fd.insert(*f.params.first()?);
        }
        if params.get(1) == Some(&Kind::Bytes) {
            bytes.insert(f.params[1]);
            f.params.push(len);
        }
        let mut uses = vec![0; f.types.len()];
        for b in &f.blocks {
            for v in b
                .insts
                .iter()
                .flat_map(|i| i.operands())
                .chain(b.term.as_ref()?.uses())
            {
                uses[v.index()] += 1;
            }
        }
        for b in &mut f.blocks {
            self.failure = format!("{} file block {}", f.name, b.id.index());
            let old = std::mem::take(&mut b.insts);
            let out = &mut b.insts;
            for (n, i) in old.iter().enumerate() {
                let operation = match i {
                    Call { target, .. } => bodies.iter().find(|b| b.entry == Some(*target))?.mir.name.to_string(),
                    HostInvoke { native_id, .. } => common::HOST_NATIVES.iter().find(|h| h.id == *native_id)?.name.to_string(),
                    _ => format!("{i:?}").split_whitespace().next()?.to_owned(),
                };
                self.failure = format!("{} file block {}: {operation}", f.name, b.id.index());
                let tail = &old[n + 1..];
                match i {
                    String { dest, idx } if owns && uses[dest.index()] == 1 => {
                        let append = match self.strings.get(*idx as usize)?.as_str() {
                            "r" if reading => 2,
                            "w" if !reading => 0,
                            "a" if !reading => 1,
                            _ => return None,
                        };
                        modes.insert(*dest, append);
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        layout: 2,
                        args,
                        ..
                    } if owns && host(i, "open") => {
                        let [path, mode] = args.as_slice() else {
                            return None;
                        };
                        if *path != f.params[0]
                            || b.id != f.entry
                            || open.replace(*dest).is_some()
                            || uses[dest.index()] != 3
                        {
                            return None;
                        }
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
                        ] = tail
                        else {
                            return None;
                        };
                        let Some(Terminator::Br {
                            cond,
                            not_taken,
                            taken,
                        }) = b.term
                        else {
                            return None;
                        };
                        if (dest, one, bit, zero, *test) != (lhs, rhs, x, y, cond)
                            || taken == not_taken
                        {
                            return None;
                        }
                        acquire = Some(not_taken);
                        let flag = constant(&mut f.types, out, *modes.get(mode)?);
                        out.push(direct(*dest, "rf_file_open", &[*path, flag]));
                    }
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    } if open == Some(*src) && acquire == Some(b.id) && n == 0 => {
                        fd.insert(*dest);
                        out.push(cleanup::copy(*dest, *src));
                    }
                    CowPin { src, dest } if fd.contains(src) && uses[dest.index()] == 0 => {}
                    FreeEarly { dest, value, .. } | ClearWord { dest, value }
                        if fd.contains(value) && uses[dest.index()] == 0 => {}
                    Phi {
                        dest,
                        ty: MirTy::HeapRef | MirTy::I64,
                        args,
                    } if !owns
                        && args
                            .iter()
                            .any(|(_, v)| fd.contains(v) || bytes.contains(v)) =>
                    {
                        let set = if args.iter().any(|(_, v)| fd.contains(v)) {
                            &mut fd
                        } else {
                            &mut bytes
                        };
                        if !args.iter().all(|(_, v)| v == dest || set.contains(v)) {
                            return None;
                        }
                        set.insert(*dest);
                        out.push(Phi {
                            dest: *dest,
                            ty: MirTy::I64,
                            args: args.clone(),
                        });
                    }
                    ArrayLen { dest, array } if bytes.contains(array) => {
                        out.push(cleanup::copy(*dest, len))
                    }
                    Call {
                        dest,
                        dest_hi: None,
                        dest_more,
                        target,
                        args,
                    } if reading
                        && dest_more.is_empty()
                        && args.len() == 1
                        && fd.contains(&args[0]) =>
                    {
                        if read_result.replace(*dest).is_some()
                            || self.function(*target, vec![Kind::Reader], vec![], bodies)?
                                != Kind::ByteResult
                        {
                            return None;
                        }
                        handles.insert(b.id);
                        out.push(Call {
                            dest: *dest,
                            dest_hi: None,
                            dest_more: vec![],
                            target: *target,
                            args: vec![args[0], result_slot?],
                        });
                    }
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef | MirTy::NicheRes,
                    } if reading && !fd.contains(src) && Some(*src) != open => {
                        out.push(cleanup::copy(*dest, *src))
                    }
                    Call {
                        dest,
                        dest_hi,
                        dest_more,
                        target,
                        args,
                    } if !reading && dest_more.is_empty() && fd.contains(args.first()?) => {
                        let mut actual = args.clone();
                        let mut kinds = vec![Kind::Writer];
                        if args.len() > 1 {
                            if !bytes.contains(&args[1]) || args.len() > 3 || dest_hi.is_none() {
                                return None;
                            }
                            kinds.push(Kind::Bytes);
                            if args.len() == 3 {
                                if f.types[args[2].index()] != MirTy::I64
                                    || fd.contains(&args[2])
                                    || bytes.contains(&args[2])
                                {
                                    return None;
                                }
                                kinds.push(Kind::Word);
                            }
                            actual.push(len);
                        } else if dest_hi.is_some() {
                            return None;
                        }
                        if self.function(*target, kinds, vec![], bodies)? != Kind::IoStatus {
                            return None;
                        }
                        handles.insert(b.id);
                        if dest_hi.is_some() {
                            failures.insert(*dest);
                        } else {
                            tags.insert(*dest);
                        }
                        out.push(Call {
                            dest: *dest,
                            dest_hi: *dest_hi,
                            dest_more: vec![],
                            args: actual,
                            target: *target,
                        });
                    }
                    HostInvoke {
                        dest,
                        dest_hi: Some(tag),
                        layout: 3,
                        args,
                        ..
                    } if host(i, "write_from")
                        && ((params == [Kind::Writer, Kind::Bytes, Kind::Word]
                            && *args == f.params[..3])
                            || (stream
                                && args.len() == 3
                                && fd.contains(&args[0])
                                && bytes.contains(&args[1])
                                && !fd.contains(&args[2])
                                && !bytes.contains(&args[2]))) =>
                    {
                        out.push(direct(
                            *dest,
                            if stream {
                                "rf_write_from"
                            } else {
                                "rf_file_write"
                            },
                            &[args[0], args[1], len, args[2]],
                        ));
                        if stream {
                            failures.insert(*dest);
                        }
                        out.push(direct(*tag, "rf_write_failed", &[*dest]));
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        layout: 1,
                        args,
                        ..
                    } if host(i, "await_writable")
                        && (params == [Kind::Writer] || stream)
                        && args.len() == 1
                        && fd.contains(&args[0]) =>
                    {
                        if stream {
                            tags.insert(*dest);
                        }
                        out.push(direct(
                            *dest,
                            if stream {
                                "rf_wait_output"
                            } else {
                                "rf_file_wait"
                            },
                            args,
                        ));
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        layout: 1,
                        args,
                        ..
                    } if owns && host(i, "close") && args.len() == 1 && fd.contains(&args[0]) => {
                        if !close.insert(b.id) {
                            return None;
                        }
                        tags.insert(*dest);
                        out.push(direct(*dest, "rf_file_close", args));
                    }
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    } if failures.contains(src) => {
                        failures.insert(*dest);
                        out.push(cleanup::copy(*dest, *src));
                    }
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::I64,
                    } if !fd.contains(src) && !bytes.contains(src) => {
                        out.push(cleanup::copy(*dest, *src))
                    }
                    Unary {
                        op: MirUnaryOp::Not,
                        src,
                        ..
                    } if tags.contains(src) => out.push(i.clone()),
                    Const {
                        c: MirConst::I64(_),
                        ..
                    } => out.push(i.clone()),
                    Bin {
                        op: MirBinOp::Add | MirBinOp::BitAnd | MirBinOp::Xor | MirBinOp::BitOr,
                        ..
                    }
                    | Cmp { ty: MirTy::I64, .. }
                    | Phi { ty: MirTy::I64, .. }
                        if !i
                            .operands()
                            .iter()
                            .any(|v| fd.contains(v) || bytes.contains(v)) =>
                    {
                        let mut copy = i.clone();
                        if let Bin { ty, .. } = &mut copy {
                            *ty = MirTy::I64
                        }
                        out.push(copy);
                    }
                    _ => return None,
                }
            }
            let term = b.term.as_mut()?;
            if term.uses().any(|v| fd.contains(&v) || bytes.contains(&v)) {
                return None;
            }
            match term {
                Terminator::JumpIfMatch {
                    scrutinee,
                    tag: 0,
                    payloads,
                    taken,
                    not_taken,
                } if payloads.is_empty() && failures.contains(scrutinee) => {
                    let blocked = constant(&mut f.types, out, -1);
                    let test = fresh(&mut f.types);
                    f.types[test.index()] = MirTy::Bool;
                    out.push(Cmp {
                        dest: test,
                        op: MirCmpOp::Eq,
                        ty: MirTy::I64,
                        lhs: *scrutinee,
                        rhs: blocked,
                    });
                    *term = Terminator::Br {
                        cond: test,
                        taken: *taken,
                        not_taken: *not_taken,
                    };
                }
                Terminator::Return { .. } | Terminator::Br { .. } | Terminator::Jump { .. } => {}
                _ => return None,
            }
        }
        if reading {
            read_result?;
        }
        if owns {
            // One successful acquisition, no escape or unclosed path. Merge
            // points must agree on ownership. No owner cycles or use after close.
            let acquired = acquire?;
            let mut states = BTreeMap::new();
            let mut work = vec![(f.entry, false)];
            while let Some((id, live)) = work.pop() {
                if let Some(prior) = states.insert(id, live) {
                    if prior != live {
                        return None;
                    }
                    continue;
                }
                let b = &f.blocks[id.index()];
                if handles.contains(&id) && (!live || close.contains(&id)) {
                    return None;
                }
                if close.contains(&id) && !live {
                    return None;
                }
                let after = live && !close.contains(&id);
                let term = b.term.as_ref()?;
                if matches!(term, Terminator::Return { .. }) && after {
                    return None;
                }
                for next in term.successors() {
                    if next.index() <= id.index() || next == acquired && id != f.entry {
                        return None;
                    }
                    work.push((next, after || next == acquired));
                }
            }
        }
        for ty in &mut f.types {
            if !matches!(ty, MirTy::Bool | MirTy::I64) {
                *ty = MirTy::I64
            }
        }
        f.ret_ty = Some(MirTy::I64);
        Some(())
    }
}

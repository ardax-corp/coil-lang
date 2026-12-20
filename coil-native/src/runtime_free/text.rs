//! Native 64-bit text profile. Borrow argv and literals for the process lifetime.
//! A join transfers exactly one allocation to its unique success edge.
use super::*;
use MirInst::*;
use cranelift_object::ObjectModule;
use std::string::String as Text;

use std::collections::BTreeMap;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    Word,
    Text,
    Table,
    Bytes,
    Owned,
}
pub(super) struct Pool<'a> {
    registry: &'a Registry,
    pub owns: bool,
    pub strings: &'a [Text],
    pub values: Vec<Text>,
    tables: &'a BTreeMap<u32, Vec<u64>>,
    imports: &'a [&'a str],
    slots: &'a [[u32; 3]],
    abi: crate::CAbi,
    active: BTreeSet<u32>,
    signatures: BTreeMap<Text, usize>,
    pub functions: BTreeMap<u32, (Vec<Kind>, Kind, MirFunc)>,
    pub failure: Text,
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
pub(super) fn spawns(f: &MirFunc) -> bool {
    f.blocks
        .iter()
        .any(|b| b.insts.iter().any(|i| host(i, "thread_spawn")))
}
impl<'a> Pool<'a> {
    pub(super) fn new(
        registry: &'a Registry,
        strings: &'a [Text],
        tables: &'a BTreeMap<u32, Vec<u64>>,
        imports: &'a [&'a str],
        slots: &'a [[u32; 3]],
        abi: crate::CAbi,
    ) -> Self {
        Self {
            registry,
            owns: false,
            strings,
            tables,
            imports,
            slots,
            abi,
            values: vec![],
            active: BTreeSet::new(),
            functions: BTreeMap::new(),
            signatures: BTreeMap::new(),
            failure: Text::new(),
        }
    }
    fn function(
        &mut self,
        target: Label,
        params: Vec<Kind>,
        bodies: &[NativeBody],
    ) -> Option<Kind> {
        if let Some((prior, result, _)) = self.functions.get(&target.0) {
            return (prior == &params).then_some(*result);
        }
        if self.active.len() >= 64 || !self.active.insert(target.0) {
            return None;
        }
        let mut f = bodies.iter().find(|w| w.entry == Some(target))?.mir.clone();
        self.registry.receiver(target, &mut f)?;
        let result = self.prepare(&mut f, bodies, &params, true)?;
        specialize(&mut f, bodies, &[], true, true)?;
        self.active.remove(&target.0);
        self.functions.insert(target.0, (params, result, f));
        Some(result)
    }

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
        if f.cleanup.is_some()
            || f.types[arg.index()] != MirTy::HeapRef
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

    pub(super) fn prepare(
        &mut self,
        f: &mut MirFunc,
        bodies: &[NativeBody],
        params: &[Kind],
        helper: bool,
    ) -> Option<Kind> {
        if f.cleanup.is_some()
            || f.params.len() != params.len()
            || f.ret_hi_ty.is_some()
            || !f.ret_more_tys.is_empty()
            || (helper && spawns(f))
        {
            return None;
        }
        self.failure = format!("{}: unsupported object lifetime", f.name);
        self.owns |= self.registry.lower(f)?;
        let mut result = None;
        let mut tables = BTreeSet::new();
        let mut bindings = BTreeMap::new();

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
        // Immutable byte views borrow the text storage. Pass the length as
        // a trailing word so indexing inside loops never rescans a string.
        let mut bytes = BTreeMap::new();
        for (v, kind) in f.params.clone().into_iter().zip(params) {
            match (kind, f.types[v.index()]) {
                (Kind::Table, MirTy::HeapRef) => {
                    tables.insert(v);
                }
                (Kind::Bytes, MirTy::HeapRef) => {
                    let len = fresh(&mut f.types);
                    f.params.push(len);
                    bytes.insert(v, len);
                }
                (Kind::Text, MirTy::HeapRef) => {
                    borrowed.insert(v);
                }
                (Kind::Word, MirTy::I64 | MirTy::Bool) => (),
                _ => return None,
            }
        }
        let mut arrays = BTreeSet::new();
        let mut successes = std::collections::BTreeMap::new();
        for (bid, b) in f.blocks.iter_mut().enumerate() {
            let old = std::mem::take(&mut b.insts);
            let mut body = &old[..];
            let out = &mut b.insts;
            let mut owned = BTreeSet::new();
            if let Some((v, join)) = successes.remove(&BlockId(bid as u32)) {
                let [
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    },
                    _,
                    ..,
                ] = body
                else {
                    return None;
                };
                if *src != v {
                    return None;
                }
                if join {
                    if uses[dest.index()] != 1 {
                        return None;
                    }
                    owned.insert(*dest);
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
                self.failure = format!(
                    "{} block {bid}: {}",
                    f.name,
                    format!("{i:?}").split_whitespace().next()?
                );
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
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        args,
                        ..
                    } if host(i, "to_bytes") && !matches!(rest.first(), Some(Cow { .. })) => {
                        let [s] = args.as_slice() else { return None };
                        if !borrowed.contains(s) {
                            return None;
                        }
                        let len = fresh(&mut f.types);
                        out.push(direct(len, "strlen", &[*s]));
                        out.push(Bin {
                            dest: *dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: *s,
                            rhs: *s,
                        });
                        bytes.insert(*dest, len);
                    }
                    Phi {
                        dest,
                        ty: MirTy::HeapRef,
                        args,
                    } if args.iter().any(|(_, v)| bytes.contains_key(v)) => {
                        // Only loop-invariant views. A different incoming
                        // pointer would require a matching length phi.
                        let src = args.iter().find(|(_, v)| v != dest)?.1;
                        if !args.iter().all(|(_, v)| *v == src || v == dest) {
                            return None;
                        }
                        bytes.insert(*dest, *bytes.get(&src)?);
                        out.push(Phi {
                            dest: *dest,
                            ty: MirTy::I64,
                            args: args.clone(),
                        });
                    }
                    Index {
                        dest, array, index, ..
                    } if bytes.contains_key(array) => {
                        out.push(direct(*dest, "rf_byte", &[*array, bytes[array], *index]));
                    }
                    ArrayLen { dest, array } if bytes.contains_key(array) => {
                        let len = bytes[array];
                        out.push(Bin {
                            dest: *dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: len,
                            rhs: len,
                        });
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
                    LoadStatic { dest, slot } if self.tables.contains_key(slot) => {
                        let key = constant(&mut f.types, out, i64::from(*slot));
                        out.push(direct(*dest, "rf_table", &[key]));
                        tables.insert(*dest);
                    }
                    LoadStatic { dest, slot }
                        if !self.imports.is_empty() && uses[dest.index()] == 1 =>
                    {
                        bindings.insert(*dest, *slot);
                        out.push(Const {
                            dest: *dest,
                            c: MirConst::I64(0),
                        });
                        f.types[dest.index()] = MirTy::I64;
                    }
                    ExternCall { sig, args, .. } => {
                        let symbol = sig.symbol.as_str();
                        let pos = self.imports.iter().position(|s| *s == symbol)?;
                        if args.len() != sig.params.len() + 3
                            || self.imports.is_empty()
                            || symbol.starts_with("rf_")
                            || symbol.starts_with("coil_bootstrap_")
                            || matches!(
                                symbol,
                                "malloc"
                                    | "free"
                                    | "memcpy"
                                    | "strlen"
                                    | "main"
                                    | "wmain"
                                    | "GetProcessHeap"
                                    | "HeapAlloc"
                                    | "HeapFree"
                                    | "putchar"
                                    | "getchar"
                            )
                            || sig.variadic.is_some()
                            || !sig.structs.is_empty()
                            || sig.params.iter().any(|p| *p != common::tag::INT)
                            || sig.ret != common::tag::INT
                            || self
                                .signatures
                                .insert(symbol.to_string(), sig.params.len())
                                .is_some_and(|n| n != sig.params.len())
                        {
                            return None;
                        }
                        crate::direct_extern(sig, self.abi)?;
                        for (v, slot) in args.iter().take(3).zip(*self.slots.get(pos)?) {
                            if bindings.remove(v) != Some(slot) {
                                return None;
                            }
                        }
                        out.push(i.clone());
                    }
                    ArrayLen { dest, array } if tables.contains(array) => {
                        out.push(direct(*dest, "rf_length", &[*array]))
                    }
                    LaneIndex {
                        dest,
                        dest_hi,
                        dest_more,
                        array,
                        index,
                        shape,
                    } if tables.contains(array)
                        && *shape == MirLaneShape::default()
                        && dest_more.is_empty() =>
                    {
                        for (n, v) in [*dest, *dest_hi].into_iter().enumerate() {
                            let lane = constant(&mut f.types, out, n as i64);
                            out.push(direct(v, "rf_lane", &[*array, *index, lane]));
                        }
                    }
                    Phi {
                        dest,
                        ty: MirTy::HeapRef,
                        args,
                    } if args.iter().any(|(_, v)| tables.contains(v))
                        && args.iter().all(|(_, v)| v == dest || tables.contains(v)) =>
                    {
                        tables.insert(*dest);
                        out.push(Phi {
                            dest: *dest,
                            ty: MirTy::I64,
                            args: args.clone(),
                        });
                    }
                    Call {
                        dest,
                        target,
                        args,
                        dest_hi: None,
                        dest_more,
                    } if dest_more.is_empty() => {
                        let mut kinds = vec![];
                        let mut consumed = vec![];
                        for v in args {
                            kinds.push(if bytes.contains_key(v) {
                                Kind::Bytes
                            } else if tables.contains(v) {
                                Kind::Table
                            } else if borrowed.contains(v) {
                                Kind::Text
                            } else if owned.remove(v) {
                                consumed.push(*v);
                                Kind::Text
                            } else if matches!(f.types[v.index()], MirTy::I64 | MirTy::Bool) {
                                Kind::Word
                            } else {
                                return None;
                            });
                        }
                        let returned = self.function(*target, kinds, bodies)?;
                        match returned {
                            Kind::Word => (),
                            Kind::Text if consumed.is_empty() => {
                                borrowed.insert(*dest);
                            }
                            Kind::Owned if uses[dest.index()] == 1 => {
                                owned.insert(*dest);
                            }
                            _ => return None,
                        }
                        let mut call = i.clone();
                        if let Call { args: actual, .. } = &mut call {
                            actual.extend(args.iter().filter_map(|v| bytes.get(v).copied()));
                        }
                        out.push(call);
                        for v in consumed {
                            out.push(direct(fresh(&mut f.types), "coil_bootstrap_rf_drop", &[v]));
                        }
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        native_id: common::STRING_CONCAT_ID,
                        args,
                        ..
                    } if args.len() == 2 && uses[dest.index()] == 1 => {
                        let tmp = fresh(&mut f.types);
                        out.push(direct(tmp, "coil_bootstrap_rf_concat", args));
                        for v in args {
                            if owned.remove(v) {
                                out.push(direct(
                                    fresh(&mut f.types),
                                    "coil_bootstrap_rf_drop",
                                    &[*v],
                                ));
                            } else if !borrowed.contains(v) {
                                return None;
                            }
                        }
                        out.push(direct(*dest, "rf_require", &[tmp]));
                        owned.insert(*dest);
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
                        let take = owned.remove(s);
                        if !take && !borrowed.contains(s) {
                            return None;
                        }
                        let flag = constant(&mut f.types, out, i64::from(take));
                        out.push(direct(*n, "coil_bootstrap_rf_output", &[*s, flag]));
                        body = tail;
                        continue;
                    }
                    HostInvoke { dest, args, .. }
                        if !helper && host(i, "env_exit") && args.len() == 1 =>
                    {
                        out.push(direct(*dest, "rf_exit", args))
                    }
                    HostInvoke { args, .. }
                        if host(i, "thread_spawn") && borrowed.contains(args.get(1)?) =>
                    {
                        out.push(i.clone())
                    }
                    LoadStatic { .. } | Call { .. } => return None,
                    HostInvoke { .. } if !scalar(i) => return None,
                    _ => out.push(i.clone()),
                }
                body = rest;
            }
            if let Some(Terminator::Return { lo: Some(v), .. }) = &b.term {
                let kind = if owned.remove(v) {
                    Kind::Owned
                } else if borrowed.contains(v) {
                    Kind::Text
                } else if matches!(f.ret_ty, Some(MirTy::I64 | MirTy::Bool)) {
                    Kind::Word
                } else {
                    return None;
                };
                if result.replace(kind).is_some_and(|k| k != kind) {
                    return None;
                }
            }
            if !owned.is_empty() {
                return None;
            }
        }
        for t in &mut f.types {
            if *t == MirTy::HeapRef {
                *t = MirTy::I64;
            }
        }
        if !bindings.is_empty() || !successes.is_empty() {
            return None;
        }
        if f.ret_ty == Some(MirTy::HeapRef) {
            f.ret_ty = Some(MirTy::I64);
        }
        result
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

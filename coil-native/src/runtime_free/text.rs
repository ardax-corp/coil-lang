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
    Vector,
    Tagged,
    Pair,
    Presence,
    Stream,
}
pub(super) struct Pool<'a> {
    startup: &'a Startup,
    pub owns: bool,
    pub checked_index: bool,
    pub sync_output: bool,
    pub retry_output: bool,
    pub fallible: BTreeSet<u32>,
    pub strings: &'a [Text],
    pub values: Vec<Text>,

    imports: &'a [&'a str],
    slots: &'a [[u32; 3]],
    abi: crate::CAbi,
    active: BTreeSet<u32>,
    folded: BTreeMap<u32, Vec<(usize, i64)>>,
    signatures: BTreeMap<Text, MirExternSig>,
    pub returns: bootstrap_native::Returns,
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
        startup: &'a Startup,
        strings: &'a [Text],

        imports: &'a [&'a str],
        slots: &'a [[u32; 3]],
        abi: crate::CAbi,
    ) -> Self {
        Self {
            startup,
            owns: false,
            checked_index: false,
            sync_output: false,
            retry_output: false,
            fallible: BTreeSet::new(),
            strings,

            imports,
            slots,
            abi,
            values: startup.literals.clone(),
            active: BTreeSet::new(),
            folded: BTreeMap::new(),
            functions: BTreeMap::new(),
            signatures: BTreeMap::new(),
            returns: BTreeMap::new(),
            failure: Text::new(),
        }
    }
    fn function(
        &mut self,
        target: Label,
        params: Vec<Kind>,
        facts: Vec<(usize, i64)>,
        bodies: &[NativeBody],
    ) -> Option<Kind> {
        if let Some((prior, result, _)) = self.functions.get(&target.0) {
            if self
                .folded
                .get(&target.0)
                .is_some_and(|required| !required.iter().all(|fact| facts.contains(fact)))
            {
                self.failure = format!(
                    "conflicting constant arguments to specialized helper {}",
                    target.0
                );
                return None;
            }
            return (prior == &params).then_some(*result);
        }
        if self.active.len() >= 64 || !self.active.insert(target.0) {
            return None;
        }
        let mut f = bodies.iter().find(|w| w.entry == Some(target))?.mir.clone();
        // A dictionary guard can have an unreachable panic edge. Keep the
        // ordinary ABI and let the compiler prove dead edges from call-site
        // literals. Every subsequent use of this body must agree with them.
        if !facts.is_empty()
            && f.cleanup.is_none()
            && f.blocks
                .iter()
                .any(|b| b.insts.iter().any(|i| matches!(i, Panic { .. })))
        {
            let mut defs = Vec::new();
            for &(index, n) in &facts {
                let param = *f.params.get(index)?;
                if f.types[param.index()] != MirTy::I64 {
                    return None;
                }
                let dest = fresh(&mut f.types);
                f.map_values(|v| if v == param { dest } else { v });
                defs.push(Const {
                    dest,
                    c: MirConst::I64(n),
                });
            }
            f.blocks[f.entry.index()].insts.splice(0..0, defs);
            native_mir::sccp(&mut f);
            f.verify().ok()?;
            f.verify_dominance().ok()?;
            self.folded.insert(target.0, facts);
        }
        self.startup.registry.receiver(target, &mut f)?;
        let outer = std::mem::take(&mut self.owns);
        let result = self.prepare(&mut f, bodies, &params, true)?;
        specialize(&mut f, bodies, &[], true, true)?;
        if !cleanup::no_unwind(&f, &self.fallible) {
            if self.owns {
                self.failure = format!(
                    "{}: potentially unwinding operation in owning frame",
                    f.name
                );
                return None;
            }
            self.fallible.insert(target.0);
        }
        self.owns = outer;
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
            || (f.ret_hi_ty.is_some()
                && (!helper || f.ret_hi_ty != Some(MirTy::I64) || f.ret_ty != Some(MirTy::I64)))
            || !f.ret_more_tys.is_empty()
            || (helper && spawns(f))
        {
            return None;
        }
        self.failure = format!("{}: unsupported object lifetime", f.name);
        self.owns |= self.startup.registry.lower(f)?;
        let mut result = None;
        let mut streams = BTreeSet::new();
        let mut tables = BTreeSet::new();
        let mut text_tables = BTreeSet::new();
        let mut bindings = BTreeMap::new();
        let mut cells = BTreeMap::new();
        let mut pending = BTreeMap::new();
        let mut constants = BTreeMap::new();
        let mut empty = BTreeSet::new();
        let mut records = BTreeMap::new();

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
        let pair_result = helper && f.ret_ty == Some(MirTy::NicheOpt);
        if pair_result {
            self.failure = format!("{}: unsupported optional payload or ownership", f.name);
            pairs::returns(f, &self.startup.registry, &uses)?;
        }
        let mut pairs = BTreeMap::new();
        let mut unpack = BTreeMap::new();
        let mut fields = BTreeMap::new();
        // Only the compiler's checked-index edge may report a bounds error.
        // Require its sole predecessor to test the actual sentinel.
        let mut bounds = BTreeSet::new();
        for b in &f.blocks {
            if let [
                ..,
                read @ HostInvoke { dest, .. },
                Const {
                    dest: zero,
                    c: MirConst::I64(0),
                },
                Cmp {
                    dest: test,
                    op: MirCmpOp::Lt,
                    ty: MirTy::I64,
                    lhs,
                    rhs,
                },
            ] = b.insts.as_slice()
                && host(read, "string_byte_at")
                && dest == lhs
                && zero == rhs
                && let Some(Terminator::Br { cond, taken, .. }) = b.term
                && cond == *test
                && preds[taken.index()] == 1
            {
                bounds.insert(taken);
            }
        }
        // Error payloads are managed IoError values. Accept only a count
        // consumed by a phi on the successful jump. Never synthesize an error.
        for b in &f.blocks {
            for i in &b.insts {
                if !host(i, "write_from") {
                    continue;
                }
                let HostInvoke { dest, .. } = i else {
                    return None;
                };
                let Some(Terminator::Br { taken, .. }) = b.term else {
                    return None;
                };
                let ok = &f.blocks[taken.index()];
                let Some(Terminator::Jump { dest: join }) = ok.term else {
                    return None;
                };
                if uses[dest.index()] != 1
                    || preds[taken.index()] != 1
                    || !ok.insts.is_empty()
                    || !f.blocks[join.index()].insts.iter().any(
                        |p| matches!(p,Phi{args,ty:MirTy::I64,..} if args.contains(&(taken,*dest))),
                    )
                {
                    return None;
                }
                self.retry_output = true;
            }
        }
        let mut borrowed = BTreeSet::new();
        let mut arrays = BTreeSet::new();
        let mut unique = BTreeSet::new();
        let mut views = Views::default();
        let mut check_vectors = vec![];
        let mut local = LocalRows::default();
        local.escape.extend(f.params.iter().copied());
        let mut check_text = vec![];

        // Immutable byte views borrow the text storage. Pass the length as
        // a trailing word so indexing inside loops never rescans a string.
        let mut bytes = BTreeMap::new();
        for (v, kind) in f.params.clone().into_iter().zip(params) {
            match (kind, f.types[v.index()]) {
                (Kind::Presence, MirTy::NicheOpt) => {
                    // A predicate helper only receives the presence bit.
                    if uses[v.index()] != 1
                        || !f.blocks.iter().any(|b| {
                            b.insts
                                .iter()
                                .any(|i| matches!(i,Unary{op:MirUnaryOp::Not,src,..} if *src==v))
                        })
                    {
                        return None;
                    }
                    f.types[v.index()] = MirTy::I64;
                }
                (Kind::Stream, MirTy::HeapRef) => {
                    streams.insert(v);
                }
                (Kind::Vector, MirTy::HeapRef) => {
                    arrays.insert(v);
                }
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

        let mut errors = BTreeMap::new();
        let mut error_words = BTreeSet::new();
        let mut successes = std::collections::BTreeMap::new();
        for (bid, b) in f.blocks.iter_mut().enumerate() {
            let old = std::mem::take(&mut b.insts);
            let mut body = &old[..];
            let out = &mut b.insts;
            let mut owned = BTreeSet::new();
            let mut captures = vec![];
            let mut commits = vec![];
            if let Some((id, words)) = unpack.remove(&b.id) {
                let [
                    Cast {
                        dest,
                        src,
                        to: MirTy::HeapRef,
                        kind: MirCastKind::Word,
                    },
                    tail @ ..,
                ] = body
                else {
                    return None;
                };
                if id != *src {
                    return None;
                }
                fields.insert(*dest, (words, uses[dest.index()]));
                body = tail;
            }
            if let Some(payload) = errors.remove(&BlockId(bid as u32)) {
                let [
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    },
                    tail @ ..,
                ] = body
                else {
                    return None;
                };
                if *src != payload {
                    return None;
                }
                borrowed.insert(*dest);
                out.push(Bin {
                    dest: *dest,
                    op: MirBinOp::BitOr,
                    ty: MirTy::I64,
                    lhs: payload,
                    rhs: payload,
                });
                body = tail;
            }
            if let Some((v, join)) = successes.remove(&BlockId(bid as u32)) {
                let [
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    },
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
                    Const {
                        dest,
                        c: MirConst::I64(n),
                    } => {
                        constants.insert(*dest, *n);
                        out.push(i.clone());
                    }
                    Alloc {
                        dest,
                        kind: MirAllocKind::Array,
                        elems,
                        ..
                    } if elems.is_empty() => {
                        let [
                            GcBarrier {
                                object, dest: v, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if dest != object || uses[v.index()] != 1 || uses[dest.index()] != 1 {
                            return None;
                        }
                        empty.insert(*v);
                        body = tail;
                        continue;
                    }
                    Alloc {
                        dest,
                        kind: MirAllocKind::Object { type_id, nfields },
                        elems,
                        ..
                    } if common::is_record_type_id(*type_id) && elems.is_empty() => {
                        let [
                            GcBarrier {
                                object, dest: v, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        let n = *nfields as usize;
                        if dest != object || uses[dest.index()] != 1 || uses[v.index()] != n + 1 {
                            return None;
                        }
                        let stores = tail.get(..n)?;
                        for (k, i) in stores.iter().enumerate() {
                            if !matches!(i,HeapFieldStore{object,index,owned:None,dest,..} if object==v && *index as usize==k && uses[dest.index()]==0)
                            {
                                return None;
                            }
                        }
                        records.insert(*v, stores.to_vec());
                        body = &tail[n..];
                        continue;
                    }
                    // An exclusive one-element FFI out vector is a stack
                    // cell for this frame. Its only consumers are matching
                    // pointer arguments and checked length/index reads.
                    Alloc {
                        dest,
                        kind: MirAllocKind::Array,
                        elems,
                        kinds,
                    } if matches!(kinds, 1 | 3) => {
                        let [init] = elems.as_slice() else {
                            return None;
                        };
                        let [
                            GcBarrier {
                                object, dest: a, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if object != dest
                            || uses[dest.index()] != 1
                            || uses[a.index()] != 2
                            || constants.get(init) != Some(&0)
                        {
                            return None;
                        }
                        pending.insert(*a, (*init, if *kinds == 1 { 0 } else { 1 }));
                        body = tail;
                        continue;
                    }
                    Cow {
                        src,
                        dest,
                        field: None,
                        unique: write,
                    } if arrays.contains(src) => {
                        let [
                            GcBarrier {
                                object, dest: v, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if dest != object || uses[dest.index()] != 1 {
                            return None;
                        }
                        arrays.insert(*v);
                        local.edges.push((*src, *v));
                        if *write {
                            unique.insert(*v);
                        }
                        let slot = views.slot(&mut f.types);
                        out.push(direct(*v, "rf_copy_view", &[slot, *src]));
                        body = tail;
                        continue;
                    }
                    ClearWord { dest, value }
                        if arrays.contains(value) || borrowed.contains(value) =>
                    {
                        if uses[dest.index()] != 0 {
                            return None;
                        }
                    }
                    HostInvoke {
                        dest,
                        args,
                        dest_hi: None,
                        ..
                    } if host(i, "string_keep") && args.len() == 1 && owned.contains(&args[0]) => {
                        if !matches!(rest.first(),Some(ArrayPush{value,..}) if value==dest)
                            || uses[dest.index()] != 1
                        {
                            return None;
                        }
                        owned.remove(&args[0]);
                        owned.insert(*dest);
                        out.push(Bin {
                            dest: *dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: args[0],
                            rhs: args[0],
                        });
                    }
                    HostInvoke {
                        dest,
                        args,
                        dest_hi: None,
                        ..
                    } if host(i, "string_keep")
                        && args.len() == 1
                        && borrowed.contains(&args[0]) =>
                    {
                        borrowed.insert(*dest);
                        out.push(Bin {
                            dest: *dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: args[0],
                            rhs: args[0],
                        });
                    }
                    ArrayPush {
                        array,
                        dest,
                        value,
                        owned: None,
                    } if arrays.contains(array)
                        && (borrowed.contains(value) || owned.contains(value)) =>
                    {
                        let [
                            GcBarrier {
                                object, dest: v, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if object != dest || uses[dest.index()] != 1 {
                            return None;
                        }
                        let slot = views.slot(&mut f.types);
                        arrays.insert(*v);
                        local.edges.push((*v, *array));
                        let adopt = owned.remove(value);
                        if adopt {
                            local.managed.insert(*array);
                            watch(&mut f.types, out, *value);
                        }
                        if !owned.is_empty() {
                            return None;
                        }
                        let next = fresh(&mut f.types);
                        out.push(direct(
                            next,
                            "coil_bootstrap_rf_append",
                            &[slot, *array, *value],
                        ));
                        if adopt {
                            out.push(direct(
                                fresh(&mut f.types),
                                "coil_bootstrap_rf_adopt",
                                &[next, *value],
                            ));
                            out.push(direct(fresh(&mut f.types), "rf_disarm", &[*value]));
                        }
                        out.push(direct(*v, "rf_publish", &[next, *array]));
                        body = tail;
                        continue;
                    }
                    Cow {
                        src,
                        dest,
                        unique: true,
                        field: None,
                    } => {
                        let [
                            GcBarrier {
                                object, dest: v, ..
                            },
                            ClearWord { value, .. },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if src != value
                            || object != dest
                            || uses[dest.index()] != 1
                            || uses[src.index()] != 2
                        {
                            return None;
                        }
                        if let Some((init, width)) = pending.remove(src) {
                            cells.insert(*v, width);
                            out.push(direct(*v, "rf_out_cell", &[init]));
                        } else {
                            bytes.insert(*v, *bytes.get(src)?);
                            out.push(Bin {
                                dest: *v,
                                op: MirBinOp::BitOr,
                                ty: MirTy::I64,
                                lhs: *src,
                                rhs: *src,
                            });
                        }
                        body = tail;
                        continue;
                    }
                    ArrayLen { dest, array } if cells.contains_key(array) => out.push(Const {
                        dest: *dest,
                        c: MirConst::I64(1),
                    }),
                    Index {
                        dest, array, index, ..
                    } if cells.contains_key(array) => {
                        if cells[array] == 0 {
                            return None;
                        }
                        let width = constant(&mut f.types, out, cells[array]);
                        out.push(direct(*dest, "rf_out_read", &[*array, *index, width]));
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        args,
                        ..
                    } if host(i, "to_bytes")
                        && !matches!(
                            rest,
                            [Cow { .. }, GcBarrier { .. }, HostInvoke { .. }, ..]
                        ) =>
                    {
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
                    // Zero denotes a view with no backing allocation.
                    Call {
                        dest,
                        target,
                        args,
                        dest_hi: None,
                        dest_more,
                    } if args.is_empty() && dest_more.is_empty() && empty_view(*target, bodies) => {
                        arrays.insert(*dest);
                        out.push(Const {
                            dest: *dest,
                            c: MirConst::I64(0),
                        });
                    }
                    Phi {
                        dest,
                        ty: MirTy::HeapRef,
                        args,
                    } if args.iter().any(|(_, v)| arrays.contains(v)) => {
                        arrays.insert(*dest);
                        local.edges.extend(args.iter().map(|(_, v)| (*dest, *v)));
                        check_vectors.extend(args.iter().map(|(_, v)| *v));
                        let raw = fresh(&mut f.types);
                        out.push(Phi {
                            dest: raw,
                            ty: MirTy::I64,
                            args: args.clone(),
                        });
                        // Phi assignments are simultaneous, even for a loop swapping views.
                        let tmp = views.slot(&mut f.types);
                        let slot = views.slot(&mut f.types);
                        captures.push(direct(fresh(&mut f.types), "rf_forward", &[tmp, raw]));
                        commits.push(direct(*dest, "rf_forward", &[slot, tmp]));
                    }
                    ArrayLen { dest, array } if arrays.contains(array) => {
                        out.push(direct(*dest, "rf_view_length", &[*array]))
                    }
                    Index {
                        dest, array, index, ..
                    } if arrays.contains(array) => {
                        borrowed.insert(*dest);
                        if uses[dest.index()] != 1
                            || !matches!(rest,[HostInvoke{args,..},Cow{..},GcBarrier{..},HostInvoke{..},..] if host(&rest[0],"to_bytes") && args.as_slice()==[*dest])
                        {
                            local.escape.insert(*array);
                        }
                        out.push(direct(*dest, "rf_arg", &[*array, *index]));
                    }
                    // Display of a proven borrowed string preserves its bytes and
                    // lifetime. No allocation or managed read barrier is needed.
                    Stringify {
                        dest,
                        src,
                        tag: None,
                    } if borrowed.contains(src) => {
                        let [
                            GcBarrier {
                                dest: v, object, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if object != dest || uses[dest.index()] != 1 {
                            return None;
                        }
                        borrowed.insert(*v);
                        out.push(Bin {
                            dest: *v,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: *src,
                            rhs: *src,
                        });
                        body = tail;
                        continue;
                    }
                    ArrayLen { dest, array } if borrowed.contains(array) => {
                        out.push(direct(*dest, "strlen", &[*array]));
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        args,
                        ..
                    } if host(i, "string_byte_at") && self.checked_index => {
                        let [s, _] = args.as_slice() else { return None };
                        if !borrowed.contains(s) {
                            return None;
                        }
                        out.push(direct(*dest, "coil_bootstrap_rf_string_byte", args));
                    }
                    // Keep from_hir::string_index's original test and panic edge.
                    // No catches, worker scopes, cleanup pads or finalizers here.
                    Panic {
                        dest,
                        msg,
                        explicit: true,
                    } if self.checked_index && bounds.contains(&b.id) => {
                        let [String { dest: lit, idx }, Panic { .. }] = old.as_slice() else {
                            return None;
                        };
                        let message = self.strings.get(*idx as usize)?;
                        if lit != msg
                            || uses[msg.index()] != 1
                            || message != "index out of bounds"
                            || !matches!(b.term, Some(Terminator::Unreachable))
                        {
                            return None;
                        }
                        let loc = f
                            .op_locs
                            .get(dest)
                            .or_else(|| f.value_locs.get(dest))
                            .and_then(|l| self.startup.debug.location(*l));
                        let line = common::panic_header(message, loc.as_deref());
                        if line.contains('\0') {
                            return None;
                        }
                        *self.values.last_mut()? = line;
                        f.types[dest.index()] = MirTy::I64;
                        out.push(direct(*dest, "rf_report_index", &[*msg]));
                    }
                    Panic { .. } => return None,
                    String { dest, idx } => {
                        borrowed.insert(*dest);
                        self.literal(&mut f.types, out, *dest, *idx)?;
                    }
                    LoadStatic { dest, slot }
                        if self.startup.text.contains_key(slot)
                            && f.types[dest.index()] == MirTy::HeapRef =>
                    {
                        self.literal(&mut f.types, out, *dest, self.startup.text[slot])?;
                        borrowed.insert(*dest);
                    }
                    LoadStatic { dest, slot }
                        if self.startup.scalars.contains_key(slot)
                            && matches!(f.types[dest.index()], MirTy::I64 | MirTy::Bool) =>
                    {
                        let key = constant(&mut f.types, out, i64::from(*slot));
                        out.push(direct(*dest, "rf_get_word", &[key]));
                    }
                    StoreStatic { dest, slot, value }
                        if self.startup.scalars.contains_key(slot)
                            && matches!(f.types[value.index()], MirTy::I64 | MirTy::Bool) =>
                    {
                        let key = constant(&mut f.types, out, i64::from(*slot));
                        out.push(direct(*dest, "rf_set_word", &[key, *value]));
                    }
                    Index {
                        dest, array, index, ..
                    } if tables.contains(array) && f.types[dest.index()] == MirTy::I64 => {
                        let scalar = constant(&mut f.types, out, -1);
                        out.push(direct(*dest, "rf_lane", &[*array, *index, scalar]));
                    }
                    LoadStatic { dest, slot } if self.startup.groups.contains_key(slot) => {
                        let [
                            ProductLoad {
                                dest: vec,
                                object,
                                slot: field,
                            },
                            ArrayLen { dest: len, array },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if object != dest
                            || vec != array
                            || uses[vec.index()] != 1
                            || uses[dest.index()] != 1
                            || !self.startup.groups[slot].contains(field)
                        {
                            return None;
                        }
                        out.push(Const {
                            dest: *len,
                            c: MirConst::I64(0),
                        });
                        body = tail;
                        continue;
                    }
                    LoadStatic { dest, slot } if self.startup.text_tables.contains(slot) => {
                        let key = constant(&mut f.types, out, i64::from(*slot));
                        out.push(direct(*dest, "rf_table", &[key]));
                        text_tables.insert(*dest);
                    }
                    Index {
                        dest, array, index, ..
                    } if text_tables.contains(array) && f.types[dest.index()] == MirTy::HeapRef => {
                        let key = fresh(&mut f.types);
                        let scalar = constant(&mut f.types, out, -1);
                        out.push(direct(key, "rf_lane", &[*array, *index, scalar]));
                        out.push(direct(*dest, "rf_literal", &[key]));
                        borrowed.insert(*dest);
                    }
                    LoadStatic { dest, slot } if self.startup.tables.contains_key(slot) => {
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
                        use common::tag;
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
                            || !matches!(
                                sig.ret,
                                tag::INT | tag::VOID | tag::BOOL | tag::INT32 | tag::UINT32
                            )
                            || self
                                .signatures
                                .insert(symbol.to_string(), sig.as_ref().clone())
                                .is_some_and(|prior| prior != **sig)
                        {
                            return None;
                        }
                        let slots = [
                            bindings.remove(&args[0])?,
                            bindings.remove(&args[1])?,
                            bindings.remove(&args[2])?,
                        ];
                        if !self
                            .imports
                            .iter()
                            .zip(self.slots)
                            .any(|(name, keys)| *name == symbol && *keys == slots)
                        {
                            return None;
                        }
                        for (&enc, v) in sig.params.iter().zip(&args[3..]) {
                            match common::decode_tag_operand(enc) {
                                (tag::INT, 0) if f.types[v.index()] == MirTy::I64 => (),
                                (tag::STRING, 0) if borrowed.contains(v) => (),
                                (tag::CONST_BYTES, 0) if bytes.contains_key(v) => (),
                                (tag::BYTES | tag::CONST_BYTES, 0) if cells.get(v) == Some(&1) => {}
                                (tag::INTS, ty @ (tag::UINT32 | tag::UINT64))
                                    if cells.get(v) == Some(&0) =>
                                {
                                    cells.insert(*v, if ty == tag::UINT32 { 4 } else { 8 });
                                }
                                (tag::STRUCT_REF, id) => {
                                    let layout = self.startup.layouts.get(id as usize)?;
                                    let values = record::pack(
                                        layout,
                                        &records.remove(v)?,
                                        &constants,
                                        &empty,
                                    )?;
                                    let inputs: Vec<_> = values
                                        .into_iter()
                                        .map(|n| constant(&mut f.types, out, n))
                                        .collect();
                                    out.push(direct(*v, "rf_record", &inputs));
                                }
                                _ => return None,
                            }
                        }
                        let call = crate::direct_extern(sig, self.abi)?;
                        let (params, rets) = crate::c_shape(&call, sig.params.len());
                        if call.image.is_some()
                            || params.len() != sig.params.len()
                            || params.iter().any(|p| p.value_type != I64)
                            || rets.len() > 1
                        {
                            return None;
                        }
                        self.returns.insert(
                            symbol.to_string(),
                            rets.first().map(|ty| (*ty, sig.ret == tag::INT32)),
                        );
                        out.push(i.clone());
                    }
                    ArrayLen { dest, array }
                        if tables.contains(array) || text_tables.contains(array) =>
                    {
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
                    ProductLoad { object, slot, dest } if fields.contains_key(object) => {
                        let (words, count): &mut ([ValueId; 2], usize) = fields.get_mut(object)?;
                        if f.types[dest.index()] != MirTy::I64 {
                            return None;
                        }
                        *count = count.checked_sub(1)?;
                        out.push(cleanup::copy(*dest, *words.get(*slot as usize)?));
                    }
                    Unary {
                        op: MirUnaryOp::Not,
                        src,
                        dest,
                    } if pairs.contains_key(src) => {
                        let words = pairs.remove(src)?;
                        if uses[src.index()] == 2 {
                            let Some(Terminator::Br {
                                cond, not_taken, ..
                            }) = b.term
                            else {
                                return None;
                            };
                            if cond != *dest
                                || preds[not_taken.index()] != 1
                                || unpack.insert(not_taken, (*src, words)).is_some()
                            {
                                return None;
                            }
                        } else if uses[src.index()] != 1 {
                            return None;
                        }
                        out.push(i.clone());
                    }
                    Call {
                        dest,
                        target,
                        args,
                        dest_hi,
                        dest_more,
                    } if dest_more.is_empty() => {
                        local.escape.extend(args.iter().copied());
                        let mut kinds = vec![];
                        let mut consumed = vec![];
                        for v in args {
                            kinds.push(if pairs.remove(v).is_some() {
                                if uses[v.index()] != 1 {
                                    return None;
                                }
                                Kind::Presence
                            } else if streams.contains(v) {
                                Kind::Stream
                            } else if arrays.contains(v) {
                                Kind::Vector
                            } else if bytes.contains_key(v) {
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
                        // A temporary argument cannot be retained by a caller-visible vector.
                        if !consumed.is_empty() && kinds.contains(&Kind::Vector) {
                            return None;
                        }
                        let facts = args
                            .iter()
                            .enumerate()
                            .filter_map(|(i, v)| constants.get(v).map(|n| (i, *n)))
                            .collect();
                        let returned = self.function(*target, kinds, facts, bodies)?;
                        if (returned == Kind::Tagged) != dest_hi.is_some() {
                            return None;
                        }
                        match returned {
                            Kind::Tagged if consumed.is_empty() => {
                                let hi = (*dest_hi)?;
                                let [
                                    Const {
                                        dest: zero,
                                        c: MirConst::I64(0),
                                    },
                                    Cmp {
                                        dest: test,
                                        op: MirCmpOp::Eq,
                                        ty: MirTy::I64,
                                        lhs,
                                        rhs,
                                    },
                                ] = rest
                                else {
                                    return None;
                                };
                                let Some(Terminator::Br {
                                    cond, not_taken, ..
                                }) = &b.term
                                else {
                                    return None;
                                };
                                if *lhs != hi
                                    || rhs != zero
                                    || cond != test
                                    || preds[not_taken.index()] != 1
                                    || uses[hi.index()] != 1
                                {
                                    return None;
                                }
                                errors.insert(*not_taken, *dest);
                            }
                            Kind::Pair if f.types[dest.index()] == MirTy::NicheOpt => (),
                            Kind::Word => (),
                            Kind::Vector if consumed.is_empty() => {
                                arrays.insert(*dest);
                            }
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
                            for a in actual.iter_mut() {
                                if unique.contains(a) {
                                    let place = fresh(&mut f.types);
                                    out.push(direct(
                                        place,
                                        "rf_place",
                                        &[views.slot(&mut f.types), *a],
                                    ));
                                    *a = place;
                                }
                            }
                            actual.extend(args.iter().filter_map(|v| bytes.get(v).copied()));
                            if returned == Kind::Vector {
                                actual.push(views.slot(&mut f.types));
                            }
                        }
                        if returned == Kind::Pair {
                            let Call {
                                dest: lo,
                                dest_hi,
                                dest_more,
                                ..
                            } = &mut call
                            else {
                                return None;
                            };
                            let words = [fresh(&mut f.types), fresh(&mut f.types)];
                            *lo = words[0];
                            *dest_hi = Some(words[1]);
                            dest_more.push(*dest);
                            pairs.insert(*dest, words);
                            f.types[dest.index()] = MirTy::Bool;
                        }
                        // A synchronous helper may exit before the caller resumes.
                        // Root consumed string temporaries for that path.
                        for v in &consumed {
                            watch(&mut f.types, out, *v);
                        }
                        out.push(call);
                        for v in consumed.into_iter().rev() {
                            out.push(direct(fresh(&mut f.types), "rf_unwatch", &[v]));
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
                    } if args.iter().any(|(_, v)| borrowed.contains(v)) => {
                        check_text.extend(args.iter().map(|(_, v)| *v));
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
                    HostInvoke {
                        dest,
                        args,
                        dest_hi: None,
                        ..
                    } if self.sync_output
                        && args.is_empty()
                        && (host(i, "stdout") || host(i, "stderr")) =>
                    {
                        streams.insert(*dest);
                        out.push(Const {
                            dest: *dest,
                            c: MirConst::I64(if host(i, "stdout") { 1 } else { 2 }),
                        });
                    }
                    Phi {
                        dest,
                        args,
                        ty: MirTy::HeapRef,
                    } if args.iter().any(|(_, v)| streams.contains(v))
                        && args.iter().all(|(_, v)| v == dest || streams.contains(v)) =>
                    {
                        streams.insert(*dest);
                        out.push(Phi {
                            dest: *dest,
                            args: args.clone(),
                            ty: MirTy::I64,
                        });
                    }
                    HostInvoke {
                        dest,
                        args,
                        dest_hi: Some(tag),
                        layout: 3,
                        ..
                    } if host(i, "write_from") => {
                        let [stream, buf, off] = args.as_slice() else {
                            return None;
                        };
                        let [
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
                        ] = rest
                        else {
                            return None;
                        };
                        let Some(Terminator::Br { cond, .. }) = &b.term else {
                            return None;
                        };
                        if !streams.contains(stream)
                            || uses[tag.index()] != 1
                            || *tag != *lhs
                            || zero != rhs
                            || test != cond
                        {
                            return None;
                        }
                        out.push(direct(
                            *dest,
                            "rf_write_from",
                            &[*stream, *buf, *bytes.get(buf)?, *off],
                        ));
                        out.push(direct(*tag, "rf_write_failed", &[*dest]));
                    }
                    HostInvoke {
                        dest,
                        args,
                        dest_hi: None,
                        layout: 1,
                        ..
                    } if host(i, "await_writable")
                        && args.len() == 1
                        && streams.contains(&args[0]) =>
                    {
                        let [
                            Unary {
                                dest: test,
                                src,
                                op: MirUnaryOp::Not,
                            },
                        ] = rest
                        else {
                            return None;
                        };
                        if src != dest
                            || uses[dest.index()] != 1
                            || !matches!(b.term,Some(Terminator::Br{cond,..}) if cond==*test)
                        {
                            return None;
                        }
                        out.push(direct(*dest, "rf_wait_output", args));
                    }
                    HostInvoke { dest, args, .. }
                        if (!helper || self.sync_output)
                            && owned.is_empty()
                            && host(i, "env_exit")
                            && args.len() == 1 =>
                    {
                        out.push(direct(*dest, "rf_exit", args))
                    }
                    HostInvoke { args, .. }
                        if host(i, "thread_spawn") && borrowed.contains(args.get(1)?) =>
                    {
                        out.push(i.clone())
                    }
                    Cast {
                        dest,
                        kind: MirCastKind::Word,
                        to: MirTy::I64,
                        src,
                    } if f.ret_hi_ty.is_some()
                        && borrowed.contains(src)
                        && uses[dest.index()] == 1 =>
                    {
                        error_words.insert(*dest);
                        out.push(Bin {
                            dest: *dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: *src,
                            rhs: *src,
                        });
                    }
                    LoadStatic { .. } | Call { .. } => return None,
                    HostInvoke { .. } if !scalar(i) => return None,
                    _ => out.push(i.clone()),
                }
                body = rest;
            }
            let at = out.iter().take_while(|i| matches!(i, Phi { .. })).count();
            out.splice(at..at, captures.into_iter().chain(commits));
            if let Some(Terminator::Return {
                lo: Some(v), hi, ..
            }) = &mut b.term
            {
                let kind = if pair_result {
                    Kind::Pair
                } else if let Some(tag) = *hi {
                    match constants.get(&tag)? {
                        0 if f.types[v.index()] == MirTy::I64 && !error_words.contains(v) => (),
                        1 if error_words.remove(v) => (),
                        _ => return None,
                    }
                    Kind::Tagged
                } else if owned.remove(v) {
                    Kind::Owned
                } else if arrays.contains(v) && helper {
                    local.escape.insert(*v);
                    Kind::Vector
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
        if !pairs.is_empty() || !unpack.is_empty() || fields.values().any(|(_, count)| *count != 0)
        {
            return None;
        }
        if !errors.is_empty()
            || !error_words.is_empty()
            || !check_vectors.iter().all(|v| arrays.contains(v))
            || !check_text.iter().all(|v| borrowed.contains(v))
        {
            return None;
        }
        if !local.closed() {
            self.failure = format!("{}: owned vector element may escape its frame", f.name);
            return None;
        }
        views.finish(f, result? == Kind::Vector)?;
        for t in &mut f.types {
            if *t == MirTy::HeapRef {
                *t = MirTy::I64;
            }
        }
        if !pending.is_empty()
            || !bindings.is_empty()
            || !records.is_empty()
            || !successes.is_empty()
        {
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
    p.set_host_grants(compiler::HostGrants {
        allow_memory: vec![Text::new()],
        allow_libc: true,
        ..Default::default()
    });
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
    let compiled = p.compile_src(&format!(
        "{}\n{provider}",
        concat!(
            include_str!("strings.coil"),
            "\n",
            include_str!("views.coil")
        )
    ));
    let bodies = native_mir::take_native_capture();
    compiled.map_err(|e| format!("text provider: {e:?}"))?;
    for (name, imports) in [
        ("system_alloc", alloc),
        ("system_free", free),
        ("rf_string_byte", &["strlen"]),
        ("rf_drop", &["strlen", "coil_bootstrap_system_free"]),
        (
            "rf_release",
            &["coil_bootstrap_system_free", "coil_bootstrap_rf_drop"],
        ),
        ("rf_adopt", &["coil_bootstrap_system_alloc", "rf_exit"]),
        ("rf_assign", &["coil_bootstrap_rf_release"]),
        (
            "rf_append",
            &[
                "rf_view_length",
                "rf_items",
                "rf_exit",
                "coil_bootstrap_system_alloc",
                "memcpy",
                "coil_bootstrap_rf_assign",
            ],
        ),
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

// Inline a pure vector constructor or its zero-argument forwarding helper.
fn empty_view(target: Label, bodies: &[NativeBody]) -> bool {
    let Some(f) = bodies
        .iter()
        .find(|b| b.entry == Some(target))
        .map(|b| &b.mir)
    else {
        return false;
    };
    if empty_vector(f) {
        return true;
    }
    let [b] = f.blocks.as_slice() else {
        return false;
    };
    let [
        Call {
            target,
            dest,
            args,
            dest_hi: None,
            dest_more,
        },
    ] = b.insts.as_slice()
    else {
        return false;
    };
    f.params.is_empty()
        && f.cleanup.is_none()
        && f.ret_ty == Some(MirTy::HeapRef)
        && args.is_empty()
        && dest_more.is_empty()
        && returns(b, *dest)
        && bodies
            .iter()
            .any(|inner| inner.entry == Some(*target) && empty_vector(&inner.mir))
}

// The word emitter's existing record primitive allocates aligned stack slots.
// All views are initialized on entry, including those on untaken branches.
// A vector result is copied into caller storage before the frame releases it.
#[derive(Default)]
struct Views {
    slots: Vec<ValueId>,
    entry: Vec<MirInst>,
}
impl Views {
    fn slot(&mut self, types: &mut Vec<MirTy>) -> ValueId {
        let z = constant(types, &mut self.entry, 0);
        let ptr = fresh(types);
        self.entry.push(direct(ptr, "rf_record", &[z, z, z, z]));
        let slot = fresh(types);
        self.entry.push(direct(slot, "rf_open_view", &[ptr]));
        self.slots.push(slot);
        slot
    }
    fn finish(self, f: &mut MirFunc, vector: bool) -> Option<()> {
        if !vector && self.slots.is_empty() {
            return Some(());
        }
        if f.entry.index() != 0
            || self.slots.len() > 1024
            || f.blocks.iter().any(|b| {
                b.term
                    .as_ref()
                    .is_some_and(|t| t.successors().any(|s| s.index() == 0))
            })
        {
            return None;
        }
        let ret = vector.then(|| {
            let p = fresh(&mut f.types);
            f.params.push(p);
            p
        });
        f.blocks.first_mut()?.insts.splice(0..0, self.entry);
        for b in &mut f.blocks {
            if let Some(Terminator::Return { lo: Some(v), .. }) = &mut b.term {
                if let Some(slot) = ret {
                    let result = fresh(&mut f.types);
                    b.insts.push(direct(result, "rf_copy_view", &[slot, *v]));
                    *v = result;
                }
                // rf_exit drains the entire active view chain itself.
                if b.insts
                    .iter()
                    .any(|i| matches!(i, ExternCall { sig, .. } if sig.symbol == "rf_exit"))
                {
                    continue;
                }
                for slot in self.slots.iter().rev() {
                    b.insts
                        .push(direct(fresh(&mut f.types), "rf_close_view", &[*slot]));
                }
            }
        }
        Some(())
    }
}

fn watch(types: &mut Vec<MirTy>, out: &mut Vec<MirInst>, v: ValueId) {
    let z = constant(types, out, 0);
    let frame = fresh(types);
    out.push(direct(frame, "rf_record", &[v, z]));
    out.push(direct(fresh(types), "rf_watch", &[frame]));
}

// Borrowing an owned element across a call or mutation would need a
// separate string owner. Require immediate discarded output for now.
#[derive(Default)]
struct LocalRows {
    managed: BTreeSet<ValueId>,
    escape: BTreeSet<ValueId>,
    edges: Vec<(ValueId, ValueId)>,
}
impl LocalRows {
    fn closed(mut self) -> bool {
        if self.managed.is_empty() {
            return true;
        }
        loop {
            let count = self.managed.len();
            for (a, b) in &self.edges {
                if self.managed.contains(a) || self.managed.contains(b) {
                    self.managed.extend([*a, *b]);
                }
            }
            if self.managed.len() == count {
                return self.managed.is_disjoint(&self.escape);
            }
        }
    }
}

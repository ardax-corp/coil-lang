//! Promote a read-only record built from an indexed store. The caller
//! supplies every addressable slot. Only retained vector prefixes and
//! scalar words cross the return boundary, never a callee frame address.
use super::*;
use managed::Field;

pub(super) fn hint(f: &MirFunc, bodies: &[NativeBody]) -> Option<u32> {
    f.blocks.iter().find_map(|b| {
        let [
            ..,
            ProductLoad { dest: child, .. },
            Cow {
                src,
                unique: false,
                field: None,
                ..
            },
            GcBarrier { dest, .. },
            Call {
                target,
                args,
                dest: obj,
                ..
            },
            Cast {
                src: value,
                to: MirTy::NicheRes,
                ..
            },
        ] = b.insts.as_slice()
        else {
            return None;
        };
        let callee = &bodies.iter().find(|w| w.entry == Some(*target))?.mir;
        (src == child
            && args.first() == Some(dest)
            && value == obj
            && callee.blocks.len() == 1
            && callee.blocks[0].insts.iter().any(|i| {
                matches!(
                    i,
                    Alloc {
                        kind: MirAllocKind::Object { nfields: 3.., .. },
                        ..
                    }
                )
            }))
        .then_some(target.0)
    })
}

pub(super) fn frame(types: &mut Vec<MirTy>, out: &mut Vec<MirInst>, fields: Vec<ValueId>) -> ValueId {
    let mut args = vec![
        constant(types, out, fields.len() as i64),
        constant(types, out, 1),
    ];
    args.extend(fields);
    let ptr = fresh(types);
    out.push(direct(ptr, "rf_record", &args));
    ptr
}

pub(super) fn reserve(
    pool: &Pool<'_>,
    key: u32,
    types: &mut Vec<MirTy>,
    out: &mut Vec<MirInst>,
    views: &mut Views,
) -> Option<ValueId> {
    let shape = pool.shapes.get(&key)?;
    if vacant(shape) {
        // Independent empty views need no copied lanes. Only length
        // projections are admitted, so neither identity nor writes escape.
        let words = shape.iter().map(|_| views.slot(types)).collect();
        return Some(frame(types, out, words));
    }
    let Field::Nested(child) = shape.first()? else {
        return None;
    };
    let zero = constant(types, out, 0);
    let fields = pool
        .shapes
        .get(child)?
        .iter()
        .map(|f| match f {
            Field::Scalar(_) => Some(zero),
            Field::Empty | Field::Data(Kind::Words | Kind::Packed, _) => Some(views.slot(types)),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let mut parent = vec![zero; shape.len()];
    parent[0] = frame(types, out, fields);
    Some(frame(types, out, parent))
}

struct Emitter<'a> {
    types: &'a mut Vec<MirTy>,
    out: &'a mut Vec<MirInst>,
}
impl Emitter<'_> {
    // A stored column has its own view slot. Both re-indexing and a
    // pass-through return retain the same initialized prefix.
    fn retain_store(
        &mut self,
        data: &[Field],
        source: ValueId,
        dst: ValueId,
    ) -> Option<Vec<ValueId>> {
        let mut sources = Vec::new();
        for (k, field) in data.iter().enumerate() {
            let v = self.lane(source, k);
            match field {
                Field::Scalar(_) => self.set(dst, k, v),
                Field::Empty | Field::Data(Kind::Words | Kind::Packed, _) => {
                    let view = self.lane(dst, k);
                    self.op("rf_copy_view", &[view, v]);
                }
                _ => return None,
            }
            sources.push(v);
        }
        Some(sources)
    }
    fn word(&mut self, n: i64) -> ValueId {
        constant(self.types, self.out, n)
    }
    fn op(&mut self, name: &str, args: &[ValueId]) -> ValueId {
        let v = fresh(self.types);
        self.out.push(direct(v, name, args));
        v
    }
    fn lane(&mut self, ptr: ValueId, n: usize) -> ValueId {
        let at = self.word(n as i64);
        let lane = self.word(-1);
        self.op("rf_lane", &[ptr, at, lane])
    }
    fn set(&mut self, ptr: ValueId, n: usize, v: ValueId) {
        let at = self.word(n as i64);
        self.op("rf_set_lane", &[ptr, at, v]);
    }
}

// Verify the entire factory, including field order, checked accesses,
// text keeps, the packed object layout and the absence of user drops.
// No arbitrary call, mutation or cleanup may be folded into this copy.
pub(super) struct Publication<'a> {
    pub factory: &'a MirFunc,
    pub child: u32,
    pub source: ValueId,
    pub index: ValueId,
    pub target: ValueId,
    pub key: u32,
}
impl Publication<'_> {
    pub fn emit(
        self,
        pool: &mut Pool<'_>,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
    ) -> Option<()> {
        let f = self.factory;
        let [input, index] = f.params.as_slice() else {
            return None;
        };
        let [block] = f.blocks.as_slice() else {
            return None;
        };
        let Some(Terminator::Return {
            lo: Some(ret),
            hi: None,
            ref more,
        }) = block.term
        else {
            return None;
        };
        if !more.is_empty()
            || f.cleanup.is_some()
            || f.types[input.index()] != MirTy::HeapRef
            || f.types[index.index()] != MirTy::I64
        {
            return None;
        }
        let [
            Cow {
                src,
                dest,
                unique: false,
                field: None,
            },
            GcBarrier {
                object,
                dest: copy,
                kind: MirGcKind::Safepoint,
            },
            rest @ ..,
        ] = block.insts.as_slice()
        else {
            return None;
        };
        if src != input || object != dest {
            return None;
        }
        let data = pool.shapes.get(&self.child)?;
        let mut e = Emitter { types, out };
        let dst = e.lane(self.target, 0);
        let sources = e.retain_store(data, self.source, dst)?;
        let mut rest = rest;
        let mut columns = Vec::new();
        while let [
            ProductLoad {
                dest: arr,
                object,
                slot,
            },
            Index {
                dest,
                array,
                index: i,
                ..
            },
            tail @ ..,
        ] = rest
        {
            if input != object || arr != array || i != index {
                return None;
            }
            let k = *slot as usize;
            let text = match (data.get(k)?, f.types[dest.index()]) {
                (Field::Empty, MirTy::HeapRef) => true,
                (
                    Field::Data(Kind::Words | Kind::Packed, _),
                    MirTy::I64 | MirTy::Bool | MirTy::F64,
                ) => false,
                _ => return None,
            };
            let loc = f
                .op_locs
                .get(dest)
                .or_else(|| f.value_locs.get(dest))
                .and_then(|l| pool.startup.debug.location(*l));
            let id = e.word(Pool::index_message(
                &mut pool.values,
                &f.name,
                loc.as_deref(),
            )?);
            let msg = e.op("rf_literal", &[id]);
            let v = e.op(
                if matches!(data[k], Field::Data(Kind::Packed, _)) {
                    "rf_view_byte"
                } else {
                    "rf_view_word"
                },
                &[sources[k], self.index, msg],
            );
            columns.push((*dest, v, text));
            rest = tail;
        }
        let [
            Alloc {
                dest: raw,
                kind: MirAllocKind::Object { type_id, nfields },
                kinds,
                elems,
            },
            GcBarrier {
                object,
                dest: record,
                kind: MirGcKind::Safepoint,
            },
            tail @ ..,
        ] = rest
        else {
            return None;
        };
        if raw != object
            || *record != ret
            || !elems.is_empty()
            || common::is_record_type_id(*type_id)
            || pool.startup.registry.has_drop(*type_id)
            || *nfields as usize != columns.len() + 2
            || columns.len() + 2 > common::PACKED_KIND_WORDS
        {
            return None;
        }
        let mut shape = vec![Field::Nested(self.child), Field::Scalar(0)];
        let mut layout = vec![common::WORD_POINTER, common::WORD_SCALAR];
        let mut stores = tail;
        e.set(self.target, 1, self.index);
        for k in 0..*nfields as usize {
            let (mut value, text) = match k {
                0 => (*copy, false),
                1 => (*index, false),
                _ => {
                    let (original, word, text) = columns[k - 2];
                    shape.push(if text {
                        Field::Input(k)
                    } else {
                        Field::Number(f.types[original.index()])
                    });
                    layout.push(if text {
                        common::WORD_POINTER
                    } else {
                        common::WORD_SCALAR
                    });
                    e.set(self.target, k, word);
                    (original, text)
                }
            };
            if text {
                let [
                    keep @ HostInvoke {
                        dest,
                        dest_hi: None,
                        args,
                        ..
                    },
                    tail @ ..,
                ] = stores
                else {
                    return None;
                };
                if !host(keep, "string_keep") || args.as_slice() != [value] {
                    return None;
                }
                value = *dest;
                stores = tail;
            }
            let [
                HeapFieldStore {
                    object,
                    index,
                    value: source,
                    scalar,
                    owned: None,
                    ..
                },
                tail @ ..,
            ] = stores
            else {
                return None;
            };
            if object != record
                || *index as usize != k
                || *source != value
                || *scalar != (k != 0 && !text)
            {
                return None;
            }
            stores = tail;
        }
        if !stores.is_empty() || *kinds != common::pack_word_kinds(layout) {
            return None;
        }
        if let Some(prior) = pool.shapes.get(&self.key) {
            if !matches!(prior.first(),Some(Field::Nested(v)) if *v==self.child) {
                return None;
            }
        } else {
            pool.shapes.insert(self.key, shape);
        }
        Some(())
    }
}

// Only factories already proved by Publication can supply a layout. A
// candidate merely selects a proof: every return still has to publish the
// same shape or an explicit absent value.
#[derive(Clone, Copy)]
pub(super) struct Destination {
    pub key: u32,
    pub slot: ValueId,
    pub optional: bool,
}
pub(super) fn destination(
    pool: &Pool<'_>,
    f: &mut MirFunc,
    params: &[Kind],
) -> Option<Destination> {
    if f.cleanup.is_some() || f.ret_hi_ty.is_some() {
        return None;
    }
    let optional = match f.ret_ty? {
        MirTy::NicheOpt => true,
        MirTy::HeapRef => false,
        _ => return None,
    };
    let mut inputs = params.iter().filter_map(|k| match *k {
        Kind::Record(key) if pool.indexed.contains(&key) => Some(key),
        _ => None,
    });
    let key = inputs.next()?;
    if inputs.any(|v| v != key) {
        return None;
    }
    let candidate = f.blocks.iter().any(|b| match b.insts.last() {
        Some(Cast {
            dest,
            src,
            to: MirTy::NicheOpt,
            kind: MirCastKind::Word,
        }) if optional => returns(b, *dest) && f.types[src.index()] == MirTy::HeapRef,
        Some(Call { dest, target, .. }) if !optional => target.0 == key && returns(b, *dest),
        _ => false,
    });
    candidate.then(|| Destination {
        key,
        slot: fresh(&mut f.types),
        optional,
    })
}

// The source is an immutable indexed projection. Keep each backing alive
// before copying pointers to its elements. Never return either frame's
// nested record address in place of the caller's own nested slots.
impl Destination {
    pub fn retain(
        self,
        pool: &Pool<'_>,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
        source: ValueId,
    ) -> Option<()> {
        let shape = pool.shapes.get(&self.key)?;
        let Field::Nested(child) = shape.first()? else {
            return None;
        };
        let mut e = Emitter { types, out };
        let from = e.lane(source, 0);
        let to = e.lane(self.slot, 0);
        e.retain_store(pool.shapes.get(child)?, from, to)?;
        for k in 1..shape.len() {
            let v = e.lane(source, k);
            e.set(self.slot, k, v);
        }
        Some(())
    }
}

pub(super) fn vacant(fields: &[Field]) -> bool {
    !fields.is_empty() && fields.iter().all(|f| matches!(f, Field::Vacant))
}

// Choose the existing caller-owned aggregate ABI only for a complete
// no-argument constructor. Return lowering checks every actual record.
pub(super) fn empty_result(f: &MirFunc, bodies: &[NativeBody], registry: &Registry) -> Option<u32> {
    f.blocks.iter().find_map(|b| {
        let Cast {
            dest,
            src,
            to: MirTy::NicheRes,
            kind: MirCastKind::Word,
        } = b.insts.last()?
        else {
            return None;
        };
        if !returns(b, *dest) {
            return None;
        }
        let (
            _,
            Call {
                target,
                args,
                dest_hi: None,
                dest_more,
                ..
            },
        ) = f.def_of(*src)?
        else {
            return None;
        };
        if !args.is_empty() || !dest_more.is_empty() {
            return None;
        }
        let factory = &bodies.iter().find(|w| w.entry == Some(*target))?.mir;
        vacant(&managed::constructor(factory, bodies, registry, &[])?).then_some(target.0)
    })
}

// Dynamic nodes share the existing record header and view representation.
// The parent points at a separately owned store. Publication acquires
// each column through retain_store just as for a single static call.
pub(super) fn repeated(
    pool: &Pool<'_>,
    key: u32,
    types: &mut Vec<MirTy>,
    out: &mut Vec<MirInst>,
    views: &mut Views,
) -> Option<ValueId> {
    let shape = pool.shapes.get(&key)?;
    let Field::Nested(child) = shape.first()? else {
        return None;
    };
    let fields = pool.shapes.get(child)?;
    let mut mask = 0;
    for (k, field) in fields.iter().enumerate() {
        match field {
            Field::Scalar(_) => (),
            Field::Empty | Field::Data(Kind::Words | Kind::Packed, _) => mask |= 1i64 << k,
            _ => return None,
        }
    }
    let store = views.record(types, out, fields.len(), mask)?;
    let parent = views.record(types, out, shape.len(), 0)?;
    Emitter { types, out }.set(parent, 0, store);
    Some(parent)
}

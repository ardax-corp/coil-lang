//! Inline a pure, complete field initializer into its caller's frame.
//! Each text field has its own cleanup slot, armed before the next copy.
//! The addressable record contains borrows only. Neither the record nor
//! references to its fields can escape an owning invocation.
use super::*;

#[derive(Clone, Copy)]
pub(super) enum Field {
    Input(usize),
    Literal(u32),
    Empty,
    Data(Kind, Option<(Label, i64)>),
    Scalar(i64),
}

pub(super) fn constructor(
    f: &MirFunc,
    bodies: &[NativeBody],
    registry: &Registry,
    params: &[Kind],
) -> Option<Vec<Field>> {
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    if f.cleanup.is_some()
        || f.ret_ty != Some(MirTy::HeapRef)
        || f.params.len() != params.len()
        || params.iter().any(|p| *p != Kind::Text)
    {
        return None;
    }
    let pos = b.insts.iter().position(|i| matches!(i, Alloc { .. }))?;
    let [
        Alloc {
            dest: raw,
            kind: MirAllocKind::Object { type_id, nfields },
            elems,
            kinds,
        },
        GcBarrier {
            dest: obj,
            object,
            kind: MirGcKind::Safepoint,
        },
        stores @ ..,
    ] = &b.insts[pos..]
    else {
        return None;
    };
    if raw != object
        || !elems.is_empty()
        || !returns(b, *obj)
        || registry.has_drop(*type_id)
        || !(1..=common::PACKED_KIND_WORDS).contains(&(*nfields as usize))
    {
        return None;
    }
    let mut values = BTreeMap::new();
    let mut seeded = false;
    for i in &b.insts[..pos] {
        let field = match i {
            String { idx, .. } => Field::Literal(*idx),
            Const {
                c: MirConst::I64(n),
                ..
            } => Field::Scalar(*n),
            Const {
                c: MirConst::Bool(n),
                ..
            } => Field::Scalar(i64::from(*n)),
            Call {
                target,
                args,
                dest_hi: None,
                dest_more,
                ..
            } if dest_more.is_empty() && args.is_empty() => match empty_view(*target, bodies)? {
                Kind::Vector => Field::Empty,
                layout @ (Kind::Packed | Kind::Words) => Field::Data(layout, None),
                _ => return None,
            },
            // One initializer may allocate a scalar vector from a constant.
            // Empty views and literals must not reorder any other calls.
            Call {
                target,
                args,
                dest_hi: None,
                dest_more,
                dest,
            } if !seeded
                && params.is_empty()
                && args.len() == 1
                && dest_more.is_empty()
                && f.ty(*dest) == MirTy::HeapRef
                && f.ty(args[0]) == MirTy::I64 =>
            {
                let Field::Scalar(n) = values.remove(&args[0])? else {
                    return None;
                };
                seeded = true;
                Field::Data(Kind::Words, Some((*target, n)))
            }
            _ => return None,
        };
        values.insert(i.dest(), field);
    }
    let mut result = vec![];
    for i in stores {
        match i {
            HostInvoke {
                dest,
                dest_hi: None,
                args,
                layout: 0,
                ..
            } if host(i, "string_keep") && args.len() == 1 => {
                values.insert(
                    *dest,
                    Field::Input(f.params.iter().position(|v| *v == args[0])?),
                );
            }
            HeapFieldStore {
                object,
                index,
                value,
                scalar,
                owned: None,
                ..
            } if object == obj && *index as usize == result.len() => {
                let field = values.remove(value)?;
                if matches!(field, Field::Scalar(_)) != *scalar {
                    return None;
                }
                result.push(field);
            }
            _ => return None,
        }
    }
    if !values.is_empty()
        || result.len() != *nfields as usize
        || !(params.is_empty()
            && result
                .iter()
                .all(|x| matches!(x, Field::Scalar(_) | Field::Empty | Field::Data(..)))
            || result.len() >= 2 && result.iter().any(|x| matches!(x, Field::Input(_))))
        || common::pack_word_kinds(result.iter().map(|x| {
            if matches!(x, Field::Scalar(_)) {
                common::WORD_SCALAR
            } else {
                common::WORD_POINTER
            }
        })) != *kinds
    {
        return None;
    }
    Some(result)
}

pub(super) fn construct(
    pool: &mut Pool<'_>,
    fields: &[Field],
    types: &mut Vec<MirTy>,
    out: &mut Vec<MirInst>,
    views: &mut Views,
    dest: ValueId,
    args: &[ValueId],
) -> Option<()> {
    // Existing one-lane table layout and Cranelift addressable_words.
    let mut words = vec![
        constant(types, out, fields.len() as i64),
        constant(types, out, 1),
    ];
    for field in fields {
        let input = match *field {
            Field::Scalar(n) => {
                words.push(constant(types, out, n));
                continue;
            }
            Field::Data(_, seed) => {
                let slot = views.slot(types);
                if let Some((target, n)) = seed {
                    let size = constant(types, out, n);
                    out.push(Call {
                        target,
                        dest: fresh(types),
                        args: vec![size, slot],
                        dest_hi: None,
                        dest_more: vec![],
                    });
                }
                words.push(slot);
                continue;
            }
            Field::Empty => {
                words.push(views.slot(types));
                continue;
            }
            Field::Input(i) => *args.get(i)?,
            Field::Literal(idx) => {
                let v = fresh(types);
                pool.literal(types, out, v, idx)?;
                v
            }
        };
        let owner = views.watch_slot(types);
        let zero = constant(types, out, 0);
        let end = constant(types, out, i64::MAX);
        let copy = fresh(types);
        out.push(direct(copy, "coil_bootstrap_rf_slice", &[input, zero, end]));
        let value = fresh(types);
        out.push(direct(value, "rf_require", &[copy]));
        out.push(direct(
            fresh(types),
            "coil_bootstrap_rf_replace",
            &[owner, value],
        ));
        words.push(value);
    }
    out.push(direct(dest, "rf_record", &words));
    Some(())
}

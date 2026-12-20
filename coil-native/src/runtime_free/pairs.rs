//! Scalar replacement of an immediately returned, drop-free pair.
//! Private calls return (field0, field1, present). Cranelift handles
//! register assignment or the implicit return area for the target.
use super::*;
use MirInst::*;

pub(super) fn returns(f: &mut MirFunc, registry: &Registry, uses: &[usize]) -> Option<bool> {
    let mut payload = None;
    for b in &mut f.blocks {
        let Some(Terminator::Return { lo, hi, more }) = &mut b.term else {
            continue;
        };
        let result = lo.as_ref()?;
        let (present, fields, remove) = match b.insts.as_slice() {
            [
                ..,
                Const {
                    dest: zero,
                    c: MirConst::I64(0),
                },
                Cast {
                    dest,
                    src,
                    to: MirTy::NicheOpt,
                    kind: MirCastKind::Word,
                },
            ] if zero == src && result == dest => (0, [*zero, *zero], 1),
            [
                ..,
                Alloc {
                    dest: allocation,
                    kind:
                        MirAllocKind::Object {
                            type_id,
                            nfields: 2,
                        },
                    elems,
                    kinds,
                },
                GcBarrier {
                    dest: owner,
                    object,
                    kind: MirGcKind::Safepoint,
                },
                HeapFieldStore {
                    dest: x,
                    object: a,
                    value: first,
                    index: 0,
                    scalar: true,
                    owned: None,
                },
                HeapFieldStore {
                    dest: y,
                    object: c,
                    value: second,
                    index: 1,
                    scalar: true,
                    owned: None,
                },
                Cast {
                    dest,
                    src,
                    to: MirTy::NicheOpt,
                    kind: MirCastKind::Word,
                },
            ] if result == dest
                && elems.is_empty()
                && *kinds == common::pack_word_kinds([common::WORD_SCALAR; 2])
                && !registry.has_drop(*type_id)
                && allocation == object
                && uses[allocation.index()] == 1
                && uses[owner.index()] == 3
                && a == owner
                && c == owner
                && src == owner
                && uses[x.index()] == 0
                && uses[y.index()] == 0
                && f.types[first.index()] == MirTy::I64
                && f.types[second.index()] == MirTy::I64 =>
            {
                if payload.replace(false) == Some(true) {
                    return None;
                }
                (1, [*first, *second], 5)
            }
            [
                ..,
                keep1 @ HostInvoke {
                    dest: k1, args: xs, ..
                },
                keep2 @ HostInvoke {
                    dest: k2, args: ys, ..
                },
                Alloc {
                    dest: allocation,
                    kind,
                    elems,
                    kinds,
                },
                GcBarrier {
                    dest: owner,
                    object,
                    kind: MirGcKind::Safepoint,
                },
                Cast {
                    dest,
                    src,
                    to: MirTy::NicheOpt,
                    kind: MirCastKind::Word,
                },
            ] if result == dest
                && *kind == MirAllocKind::TUPLE
                && *kinds == common::pack_word_kinds([common::WORD_POINTER; 2])
                && elems.as_slice() == [*k1, *k2]
                && uses[k1.index()] == 1
                && uses[k2.index()] == 1
                && allocation == object
                && owner == src
                && uses[owner.index()] == 1
                && uses[allocation.index()] == 1
                && text::host(keep1, "string_keep")
                && text::host(keep2, "string_keep") =>
            {
                let ([x], [y]) = (xs.as_slice(), ys.as_slice()) else {
                    return None;
                };
                if x == y
                    || uses[x.index()] != 1
                    || uses[y.index()] != 1
                    || payload.replace(true) == Some(false)
                {
                    return None;
                }
                (1, [*x, *y], 5)
            }
            _ => return None,
        };
        if uses[result.index()] != 1 || hi.is_some() || !more.is_empty() {
            return None;
        }
        b.insts.truncate(b.insts.len() - remove);
        b.insts.push(Const {
            dest: *result,
            c: MirConst::Bool(present != 0),
        });
        f.types[result.index()] = MirTy::Bool;
        more.push(*result);
        *lo = Some(fields[0]);
        *hi = Some(fields[1]);
    }

    f.set_wide_result(&[MirTy::I64, MirTy::I64, MirTy::Bool]);
    payload
}

//! Scalar replacement of an immediately returned, drop-free pair.
//! Private calls return (field0, field1, present). Cranelift handles
//! register assignment or the implicit return area for the target.
use super::*;
use MirInst::*;

pub(super) fn returns(f: &mut MirFunc, registry: &Registry, uses: &[usize]) -> Option<()> {
    let mut some = false;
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
                some = true;
                (1, [*first, *second], 5)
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
    if !some {
        return None;
    }
    f.set_wide_result(&[MirTy::I64, MirTy::I64, MirTy::Bool]);
    Some(())
}

//! Eliminate a fresh, non-finalizable aggregate of empty vectors when
//! only lengths are observed. No contents, identity or capacity may escape.
//! In particular a key index is opaque: never fabricate table cells or
//! compile a process-seeded probe into the executable.
use super::*;
use MirInst::*;
use std::collections::BTreeMap;

fn call(bodies: &[NativeBody], target: Label) -> Option<&MirFunc> {
    let f = &bodies.iter().find(|b| b.entry == Some(target))?.mir;
    (f.ret_ty == Some(MirTy::HeapRef) && f.cleanup.is_none()).then_some(f)
}
fn zero_vec(f: &MirFunc, arity: usize) -> Option<()> {
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let [
        Alloc {
            dest,
            kind: MirAllocKind::Array,
            elems,
            kinds: 1..=3,
        },
        GcBarrier {
            object, dest: vec, ..
        },
        tail @ ..,
    ] = b.insts.as_slice()
    else {
        return None;
    };
    if f.params.len() != arity
        || !elems.is_empty()
        || dest != object
        || !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==vec && more.is_empty())
    {
        return None;
    }
    match (tail, f.params.as_slice()) {
        ([], []) => Some(()),
        (
            [
                HostInvoke {
                    native_id, args, ..
                },
            ],
            [count],
        ) if *native_id as usize == common::host_native_id("vec_reserve")?
            && args.as_slice() == [*vec, *count] =>
        {
            Some(())
        }
        _ => None,
    }
}
impl Startup {
    pub fn empty_fields(&self, wrapper: &MirFunc, bodies: &[NativeBody]) -> Option<BTreeSet<u32>> {
        let [b] = wrapper.blocks.as_slice() else {
            return None;
        };
        let [
            Const {
                dest: n,
                c: MirConst::I64(0),
            },
            Call {
                dest,
                target,
                args,
                dest_hi: None,
                dest_more,
            },
        ] = b.insts.as_slice()
        else {
            return None;
        };
        if wrapper.cleanup.is_some()
            || !wrapper.params.is_empty()
            || !dest_more.is_empty()
            || args.as_slice() != [*n]
            || !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==dest && more.is_empty())
        {
            return None;
        }
        let f = call(bodies, *target)?;
        let [arg] = f.params.as_slice() else {
            return None;
        };
        let mut counts = BTreeSet::from([*arg]);
        let mut vectors = BTreeMap::new();
        let mut fields = BTreeSet::new();
        let mut result = None;
        for (i, block) in f.blocks.iter().enumerate() {
            let mut body = &block.insts[..];
            while let Some((inst, rest)) = body.split_first() {
                body = rest;
                match inst {
                    // Bounded, nonnegative reserve requests. Even the
                    // untaken branch must be free of effects and failures.
                    Const {
                        dest,
                        c: MirConst::I64(0..=4096),
                    } => {
                        counts.insert(*dest);
                    }
                    Cmp {
                        ty: MirTy::I64,
                        lhs,
                        rhs,
                        ..
                    } if counts.contains(lhs) && counts.contains(rhs) => (),
                    Phi {
                        dest,
                        ty: MirTy::I64,
                        args,
                    } if args.iter().all(|(_, v)| counts.contains(v)) => {
                        counts.insert(*dest);
                    }
                    Call {
                        dest,
                        target,
                        args,
                        dest_hi: None,
                        dest_more,
                    } if dest_more.is_empty() && args.iter().all(|a| counts.contains(a)) => {
                        zero_vec(call(bodies, *target)?, args.len())?;
                        vectors.insert(*dest, true);
                    }
                    HostInvoke {
                        native_id,
                        dest,
                        args,
                        ..
                    } if *native_id as usize == common::host_native_id("key_index_table")?
                        && args.len() == 1
                        && counts.contains(&args[0]) =>
                    {
                        vectors.insert(*dest, false);
                    }
                    Alloc {
                        dest,
                        kind: MirAllocKind::Object { type_id, nfields },
                        elems,
                        ..
                    } if elems.is_empty() && !self.registry.has_drop(*type_id) => {
                        let [
                            GcBarrier {
                                object,
                                dest: owner,
                                ..
                            },
                            stores @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if object != dest
                            || stores.len() != *nfields as usize
                            || result.replace(*owner).is_some()
                        {
                            return None;
                        }
                        for (expected, store) in stores.iter().enumerate() {
                            let HeapFieldStore {
                                object,
                                index,
                                scalar: false,
                                owned: None,
                                value,
                                ..
                            } = store
                            else {
                                return None;
                            };
                            if object != owner || *index as usize != expected {
                                return None;
                            }
                            if vectors.remove(value)? {
                                fields.insert(*index);
                            }
                        }
                        break;
                    }
                    _ => return None,
                }
            }
            let term = block.term.as_ref()?;
            match term {
                Terminator::Br { .. } | Terminator::Jump { .. }
                    if result.is_none() && term.successors().all(|next| next.index() > i) => {}
                Terminator::Return {
                    lo: Some(v),
                    hi: None,
                    more,
                } if Some(*v) == result && more.is_empty() => (),
                _ => return None,
            }
        }
        (result.is_some() && vectors.is_empty() && !fields.is_empty()).then_some(fields)
    }
}

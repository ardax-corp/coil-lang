//! Specialize a noncapturing function argument only when every path
//! supplies the same label. The normal helper cache checks later callers.
use super::*;

pub(super) fn resolve(f: &mut MirFunc, params: &[Kind]) -> Option<BTreeMap<ValueId, Label>> {
    let mut keys = BTreeMap::new();
    for (&id, k) in f.params.iter().zip(params) {
        if let Kind::Key(target) = k {
            keys.insert(id, *target);
        }
    }
    // The same unary function allocation also represents thread workers.
    // Only specialize arguments forwarded exclusively by ordinary calls.
    // The receiving helper still proves the actual indirect invocation.
    let mut forwarded = BTreeSet::new();
    let mut other = BTreeSet::new();
    for b in &f.blocks {
        other.extend(b.term.as_ref()?.uses());
        for i in &b.insts {
            match i {
                Call { args, .. } => forwarded.extend(args.iter().copied()),
                _ => other.extend(i.operands()),
            }
        }
    }
    for b in &mut f.blocks {
        for i in 1..b.insts.len() {
            // MakeFn encodes unary fixed arity in bits 16..23. The two low
            // bytes must both be zero (no captures or filled arguments).
            let Alloc {
                dest,
                kind:
                    MirAllocKind::Fn {
                        target,
                        operand: 65536,
                        mask: 0,
                    },
                ref elems,
                kinds: 0,
            } = b.insts[i - 1]
            else {
                continue;
            };
            let GcBarrier {
                dest: v,
                object,
                kind: MirGcKind::Safepoint,
            } = b.insts[i]
            else {
                continue;
            };
            if object != dest || !elems.is_empty() || !forwarded.contains(&v) || other.contains(&v)
            {
                continue;
            }
            keys.insert(v, target);
            keys.insert(dest, target);
            // No dynamic closure or code pointer crosses the private ABI.
            for (j, id) in [(i - 1, dest), (i, v)] {
                b.insts[j] = Const {
                    dest: id,
                    c: MirConst::I64(0),
                };
            }
        }
    }
    if keys.is_empty() {
        return Some(keys);
    }
    native_mir::destprop(f);
    for b in &mut f.blocks {
        if b.term.as_ref()?.uses().any(|v| keys.contains_key(&v)) {
            return None;
        }
        for i in &mut b.insts {
            match i {
                CallIndirect {
                    dest,
                    callee,
                    args,
                    dicts: 0,
                    pair: None,
                } if keys.contains_key(callee) => {
                    if args.len() != 1
                        || keys.contains_key(&args[0])
                        || f.types[args[0].index()] != MirTy::HeapRef
                        || f.types[dest.index()] != MirTy::HeapRef
                    {
                        return None;
                    }
                    *i = Call {
                        dest: *dest,
                        target: keys[callee],
                        args: args.clone(),
                        dest_hi: None,
                        dest_more: vec![],
                    };
                }
                Call { .. } => (),
                _ if i.operands().iter().any(|v| keys.contains_key(v)) => return None,
                _ => (),
            }
        }
    }
    Some(keys)
}

pub(super) fn reserves(f: &MirFunc, bodies: &[NativeBody]) -> bool {
    f.ret_ty == Some(MirTy::HeapRef)
        && f.blocks.iter().flat_map(|b| &b.insts).any(
            |i| matches!(i,Call{target,..} if capacity_view(*target,bodies,common::WORD_POINTER)),
        )
}

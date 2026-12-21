//! Provenance for a synchronous, single-use native string conversion. A raw
//! integer (including an SDL borrow) is never evidence of transfer.
use super::*;
use common::tag;

pub(super) fn acquired(i: &MirInst, input: ValueId) -> bool {
    matches!(i, ExternCall{dest,sig,..} if *dest == input && sig.ret == tag::INT
        && sig.variadic.is_none() && sig.structs.is_empty()
        && matches!((sig.symbol.as_str(),sig.params.as_slice()),
            ("SDL_GetPrefPath",[tag::STRING,tag::STRING]) | ("SDL_GetClipboardText",[])))
}

// A converter cannot re-enter the ownership boundary or dispose of the
// argument. Only the two read operations of the binding are admissible.
fn reads_only(entry: Label, bodies: &[NativeBody]) -> Option<()> {
    let mut seen = BTreeSet::new();
    let mut todo = vec![entry];
    while let Some(label) = todo.pop() {
        if !seen.insert(label.0) {
            continue;
        }
        let body = &bodies.iter().find(|w| w.entry == Some(label))?.mir;
        if body.cleanup.is_some() || spawns(body) {
            return None;
        }
        for inst in body.blocks.iter().flat_map(|b| &b.insts) {
            match inst {
                Call { target, .. } => todo.push(*target),
                ExternCall { sig, .. }
                    if !matches!(
                        (sig.symbol.as_str(), sig.params.as_slice(), sig.ret),
                        ("SDL_strlen", [tag::INT], tag::INT)
                            | ("SDL_memcpy", [tag::BYTES, tag::INT, tag::INT], tag::INT)
                    ) =>
                {
                    return None;
                }
                _ => (),
            }
        }
    }
    Some(())
}

// Require the actual call, nonnull edge, unique destructor and common
// return. No other effect may intervene before or after the destructor.
pub(super) fn disposer(f: &MirFunc, bodies: &[NativeBody]) -> Option<()> {
    let [p] = f.params.as_slice() else {
        return None;
    };
    let [entry, release, done] = f.blocks.as_slice() else {
        return None;
    };
    let [
        Call {
            dest: text,
            target,
            args,
            dest_hi: None,
            dest_more,
        },
        Const {
            dest: z,
            c: MirConst::I64(0),
        },
        Cmp {
            dest: test,
            op: MirCmpOp::Ne,
            ty: MirTy::I64,
            lhs,
            rhs,
        },
    ] = entry.insts.as_slice()
    else {
        return None;
    };
    let [
        LoadStatic { .. },
        LoadStatic { .. },
        LoadStatic { .. },
        ExternCall {
            sig, args: free, ..
        },
    ] = release.insts.as_slice()
    else {
        return None;
    };
    if f.entry != entry.id
        || !dest_more.is_empty()
        || args.as_slice() != [*p]
        || lhs != p
        || rhs != z
        || f.types[p.index()] != MirTy::I64
        || f.ret_ty != Some(MirTy::HeapRef)
        || !matches!(entry.term,Some(Terminator::Br{cond,taken,not_taken}) if cond==*test && taken==release.id && not_taken==done.id)
        || sig.symbol != "SDL_free"
        || sig.params != [tag::INT]
        || sig.ret != tag::VOID
        || !sig.structs.is_empty()
        || sig.variadic.is_some()
        || free.get(3..)? != [*p]
        || !matches!(release.term,Some(Terminator::Jump{dest}) if dest==done.id)
        || !done.insts.is_empty()
        || !returns(done, *text)
    {
        return None;
    }
    reads_only(*target, bodies)
}

//! Keep a generated instance dispatch table private. Preserve every probe,
//! including the SDK's separate null tests, but project callable fields only
//! into checked, synchronous uses of this exact instance.
use super::*;
use common::tag;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Command {
    Create,
    Destroy,
}

pub(super) fn table(f: &mut MirFunc, strings: &[Text]) -> Option<([u32; 2], [ValueId; 2])> {
    let [instance] = f.params.as_slice() else {
        return None;
    };
    if f.cleanup.is_some() || f.ret_ty != Some(MirTy::HeapRef) || f.ret_hi_ty.is_some() {
        return None;
    }
    let mut names = BTreeMap::new();
    let mut ptrs = BTreeMap::new();
    let last = f.blocks.len().checked_sub(1)?;
    let mut lanes = [None, None];
    for (n, b) in f.blocks.iter_mut().enumerate() {
        if n == last {
            let Some(Terminator::Return {
                lo: Some(ret),
                hi: None,
                more,
            }) = &b.term
            else {
                return None;
            };
            let [
                Phi {
                    dest: flag,
                    ty: MirTy::Bool,
                    ..
                },
                Alloc {
                    dest: raw,
                    kind: MirAllocKind::Object { nfields, .. },
                    elems,
                    ..
                },
                GcBarrier { dest, object, .. },
                HeapFieldStore {
                    object: record,
                    value,
                    index: 0,
                    scalar: true,
                    owned: None,
                    ..
                },
                fields @ ..,
            ] = b.insts.as_slice()
            else {
                return None;
            };
            if !more.is_empty()
                || !elems.is_empty()
                || object != raw
                || dest != ret
                || record != dest
                || value != flag
                || *nfields as usize != fields.len() + 1
            {
                return None;
            }
            for (i, field) in fields.iter().enumerate() {
                let HeapFieldStore {
                    object,
                    value,
                    index,
                    scalar: false,
                    owned: None,
                    ..
                } = field
                else {
                    return None;
                };
                if object != dest || *index as usize != i + 1 {
                    return None;
                }
                let name = ptrs.remove(value)?;
                let pos = match name {
                    "vkCreateDebugUtilsMessengerEXT" => 0,
                    "vkDestroyDebugUtilsMessengerEXT" => 1,
                    _ => continue,
                };
                if lanes[pos].replace((*index, *value)).is_some() {
                    return None;
                }
            }
            if !ptrs.is_empty() {
                return None;
            }
            b.term = Some(Terminator::Return {
                lo: Some(*flag),
                hi: None,
                more: vec![],
            });
            b.insts.truncate(1);
            break;
        }
        if !matches!(
            b.term,
            Some(Terminator::Br { .. } | Terminator::Jump { .. })
        ) {
            return None;
        }
        for i in &mut b.insts {
            if i.operands().iter().any(|v| ptrs.contains_key(v)) {
                return None;
            }
            match i {
                String { dest, idx } => {
                    names.insert(*dest, strings.get(*idx as usize)?.as_str());
                }
                ExternCall { dest, sig, args }
                    if sig.symbol == "vkGetInstanceProcAddr"
                        && sig.params == [tag::INT, tag::STRING]
                        && sig.structs.is_empty()
                        && sig.variadic.is_none()
                        && args.get(3) == Some(instance) =>
                {
                    let name = *names.get(args.get(4)?)?;
                    if sig.ret == tag::PTR {
                        ptrs.insert(*dest, name);
                        sig.ret = tag::INT;
                        f.types[dest.index()] = MirTy::I64;
                    } else if sig.ret != tag::INT {
                        return None;
                    }
                }
                Phi {
                    ty: MirTy::Bool, ..
                }
                | LoadStatic { .. }
                | Const { .. }
                | Cmp { .. } => (),
                _ => return None,
            }
        }
    }
    let [(a, x), (b, y)] = [lanes[0]?, lanes[1]?];
    Some(([a, b], [x, y]))
}

pub(super) fn signature(op: Command, sig: &MirExternSig) -> Option<()> {
    if sig.variadic.is_some() {
        return None;
    }
    match op {
        Command::Destroy
            if sig.ret == tag::VOID && sig.params == [tag::INT; 3] && sig.structs.is_empty() =>
        {
            Some(())
        }
        Command::Create if sig.ret == tag::INT32 => {
            let [tag::INT, ty, tag::INT, output] = sig.params.as_slice() else {
                return None;
            };
            let (tag::STRUCT_REF, id) = common::decode_tag_operand(*ty) else {
                return None;
            };
            let layout = sig.struct_layout(id)?;
            (common::decode_tag_operand(*output) == (tag::INTS, tag::UINT64)
                && layout.size == 48
                && layout.align == 8
                && layout.fields
                    == [
                        (0, tag::INT32),
                        (8, tag::INT),
                        (16, tag::UINT32),
                        (20, tag::UINT32),
                        (24, tag::UINT32),
                        (32, tag::UINT64),
                        (40, tag::INT),
                    ])
            .then_some(())
        }
        _ => None,
    }
}

// The only legal consumer is a guarded call in the sole successor
// dominated by the loaded flag. The instance must be unchanged. Exclude
// stores to existing objects, callbacks into Coil and intervening user calls.
pub(super) fn consumer(
    before: &[MirInst],
    after: &[MirInst],
    (table, instance): (ValueId, ValueId),
    slots: [u32; 2],
    uses: &[usize],
    constructors: &BTreeSet<ValueId>,
    layouts: &[common::CStructLayout],
) -> Option<(Command, ValueId)> {
    let projection = before.last().and_then(|i| match i {
        ProductLoad { dest, object, slot } if *dest == instance => Some((*object, *slot)),
        _ => None,
    });
    let mut info = None;
    let mut callback = None;
    let mut stores = BTreeMap::new();
    let mut address = None;
    let mut same = instance;
    for i in after {
        match i {
            ProductLoad { dest, object, slot }
                if *object == table && address.is_none() && uses[dest.index()] == 1 =>
            {
                let op = if *slot == slots[0] {
                    Command::Create
                } else if *slot == slots[1] {
                    Command::Destroy
                } else {
                    return None;
                };
                address = Some((op, *dest));
            }
            ProductLoad { dest, object, slot } => {
                if projection == Some((*object, *slot)) {
                    same = *dest;
                }
            }
            Call { dest, args, .. }
                if args.is_empty() && constructors.contains(dest) && info.is_none() =>
            {
                info = Some(*dest)
            }
            HeapFieldStore {
                object,
                index,
                value,
                ..
            } if Some(*object) == info => {
                stores.insert(*index as usize, *value);
            }
            ExternCall { dest, sig, args }
                if sig.symbol == "ms_gfx_validation_callback"
                    && sig.params.is_empty()
                    && sig.ret == tag::INT
                    && args.len() == 3 =>
            {
                callback = Some(*dest);
            }
            ExternCall { sig, args, .. } if sig.symbol.is_empty() => {
                let (op, addr) = address?;
                signature(op, sig)?;
                if args.get(2) != Some(&addr)
                    || args.get(3) != Some(&same)
                    || (op == Command::Create && args.get(4) != info.as_ref())
                {
                    return None;
                }
                if op == Command::Create {
                    // The driver retains the callback after the call. Only
                    // accept the static native function, never an arbitrary
                    // integer or a callback whose context is frame-local.
                    let (_, id) = common::decode_tag_operand(sig.params[1]);
                    let layout = layouts.get(id as usize)?;
                    let mut fields: Vec<_> = layout.fields.iter().zip(&layout.offsets).collect();
                    fields.sort_by_key(|((name, _), _)| name);
                    let pos = fields.iter().position(|(_, off)| **off == 32)?;
                    if *stores.get(&pos)? != callback? {
                        return None;
                    }
                }
                return Some((op, addr));
            }
            Const { .. }
            | LoadStatic { .. }
            | Bin { .. }
            | Alloc {
                kind: MirAllocKind::Array,
                ..
            }
            | Cow { .. }
            | GcBarrier { .. }
            | ClearWord { .. } => (),
            _ => return None,
        }
    }
    None
}

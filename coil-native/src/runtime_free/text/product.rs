//! Return two owned text projections and a Boolean without exposing a
//! stack record. Each caller watch is armed before either copy can fail.
use super::*;

#[derive(Default)]
pub(super) struct Plan {
    fields: BTreeMap<ValueId, ([ValueId; 2], ValueId)>,
    keeps: BTreeSet<ValueId>,
}

impl Plan {
    pub fn analyze(f: &MirFunc, uses: &[usize], inputs: &mut BTreeSet<ValueId>) -> Self {
        let mut plan = Self::default();
        if f.ret_ty != Some(MirTy::HeapRef) || f.ret_hi_ty.is_some() {
            return plan;
        }
        for b in &f.blocks {
            let [
                ..,
                Alloc {
                    dest: raw,
                    kind:
                        MirAllocKind::Enum {
                            tag: common::PRODUCT_TAG,
                        },
                    elems,
                    kinds,
                },
                GcBarrier {
                    dest,
                    object,
                    kind: MirGcKind::Safepoint,
                },
            ] = b.insts.as_slice()
            else {
                continue;
            };
            let [a, c, flag] = elems.as_slice() else {
                continue;
            };
            if raw != object
                || uses[raw.index()] != 1
                || uses[dest.index()] != 1
                || *kinds
                    != common::pack_word_kinds([
                        common::WORD_POINTER,
                        common::WORD_POINTER,
                        common::WORD_SCALAR,
                    ])
                || f.ty(*flag) != MirTy::Bool
                || f.ty(*a) != MirTy::HeapRef
                || f.ty(*c) != MirTy::HeapRef
                || !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==dest && more.is_empty())
            {
                continue;
            }
            // Protect temporaries during evaluation of later fields.
            for value in [a, c] {
                inputs.insert(*value);
                if let Some((_, i @ HostInvoke { args, .. })) = f.def_of(*value)
                    && host(i, "string_keep")
                    && args.len() == 1
                    && uses[value.index()] == 1
                {
                    inputs.insert(args[0]);
                    plan.keeps.insert(*value);
                }
            }
            plan.fields.insert(*dest, ([*a, *c], *flag));
        }
        plan
    }

    pub fn keeps(&self, dest: ValueId) -> bool {
        self.keeps.contains(&dest)
    }

    pub fn fields(&self, dest: ValueId) -> Option<([ValueId; 2], ValueId)> {
        self.fields.get(&dest).copied()
    }
}

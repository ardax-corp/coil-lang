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

// Project a checked result on its own edge, then merge text lanes. The
// existing text Phi snapshot pass handles any later loop backedge. Neither
// the error edge nor its literals read an uninitialized success lane.
pub(super) fn distribute(f: &mut MirFunc) -> Option<()> {
    let mut uses = vec![0; f.types.len()];
    for b in &f.blocks {
        for v in b
            .insts
            .iter()
            .flat_map(|i| i.operands())
            .chain(b.term.as_ref()?.uses())
        {
            uses[v.index()] += 1;
        }
    }
    for join in 0..f.blocks.len() {
        let [
            Phi {
                dest,
                ty: MirTy::HeapRef,
                args,
            },
            ProductLoad {
                object: a,
                slot: 0,
                dest: left,
            },
            ProductLoad {
                object: b,
                slot: 1,
                dest: right,
            },
            ..,
        ] = f.blocks[join].insts.as_slice()
        else {
            continue;
        };
        if dest != a
            || dest != b
            || uses[dest.index()] != 2
            || f.ty(*left) != MirTy::HeapRef
            || f.ty(*right) != MirTy::HeapRef
        {
            continue;
        }
        let [(ok, source), (alt, other)] = args.as_slice() else {
            continue;
        };
        let (ok, source, alt, other, left, right) = (*ok, *source, *alt, *other, *left, *right);
        if ok==alt || ok.index()>=join || alt.index()>=join || uses[source.index()]!=1 || uses[other.index()]!=1
            || ![ok,alt].iter().all(|id|matches!(f.blocks[id.index()].term,Some(Terminator::Jump{dest}) if dest.index()==join)) {continue}
        if !matches!(f.blocks[ok.index()].insts.as_slice(),[Cast{dest,src,to:MirTy::HeapRef,kind:MirCastKind::Word}] if *dest==source && f.ty(*src)==MirTy::NicheRes)
        {
            continue;
        }
        let [
            String { dest: x, .. },
            String { dest: y, .. },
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
                object,
                dest: pair,
                kind: MirGcKind::Safepoint,
            },
        ] = f.blocks[alt.index()].insts.as_slice()
        else {
            continue;
        };
        if *pair != other
            || object != raw
            || uses[raw.index()] != 1
            || elems.as_slice() != [*x, *y]
            || *kinds != common::pack_word_kinds([common::WORD_POINTER; 2])
        {
            continue;
        }
        let (x, y) = (*x, *y);
        let mut fields = Vec::new();
        for (slot, (dest, literal)) in [(left, x), (right, y)].into_iter().enumerate() {
            let field = ValueId(f.types.len() as u32);
            f.types.push(MirTy::HeapRef);
            f.blocks[ok.index()].insts.push(ProductLoad {
                object: source,
                slot: slot as _,
                dest: field,
            });
            fields.push(Phi {
                dest,
                ty: MirTy::HeapRef,
                args: vec![(ok, field), (alt, literal)],
            });
        }
        f.blocks[alt.index()].insts.truncate(2);
        f.blocks[join].insts.splice(..3, fields);
    }
    Some(())
}

// Only convert vectors whose complete provenance consists of empty
// constructors, pair pushes and Phi edges. Count every operation so that
// a late backedge can never reinterpret a plain string as a tuple.
#[derive(Default)]
pub(super) struct Rows {
    pub ids: BTreeSet<ValueId>,
    pub empty: BTreeSet<ValueId>,
    pub phis: BTreeMap<ValueId, Vec<ValueId>>,
    pub reads: BTreeMap<ValueId, usize>,
    pub sources: BTreeSet<ValueId>,
}
impl Rows {
    pub fn read(&mut self, v: ValueId) {
        *self.reads.entry(v).or_default() += 1;
    }
    pub fn validate(&mut self, uses: &[usize]) -> bool {
        if self.ids.is_empty() {
            return true;
        }
        loop {
            let old = self.ids.len();
            for (v, src) in &self.phis {
                if self.ids.contains(v) || src.iter().any(|x| self.ids.contains(x)) {
                    self.ids.insert(*v);
                    self.ids.extend(src.iter().copied());
                }
            }
            if self.ids.len() == old {
                break;
            }
        }
        for (v, src) in &self.phis {
            if self.ids.contains(v) {
                for x in src {
                    *self.reads.entry(*x).or_default() += 1;
                }
            }
        }
        self.ids.iter().all(|v| {
            (self.empty.contains(v) || self.sources.contains(v) || self.phis.contains_key(v))
                && self.reads.get(v).copied().unwrap_or(0) == uses[v.index()]
        })
    }
}

// Each append uses the ordinary persistent view and its owner chain.
// The intermediate view remains rooted if copying the second lane fails.
pub(super) fn append(
    types: &mut Vec<MirTy>,
    out: &mut Vec<MirInst>,
    views: &mut Views,
    source: ValueId,
    fields: [ValueId; 2],
    dest: ValueId,
) {
    let plain = constant(types, out, 0);
    let mut view = source;
    for field in fields {
        let copy = fresh(types);
        clone_text(types, out, field, copy);
        watch(types, out, copy);
        let slot = views.slot(types);
        let next = fresh(types);
        out.push(direct(
            next,
            "coil_bootstrap_rf_append",
            &[slot, view, copy, plain],
        ));
        out.push(direct(
            fresh(types),
            "coil_bootstrap_rf_adopt",
            &[next, copy],
        ));
        out.push(direct(fresh(types), "rf_disarm", &[copy]));
        view = next;
    }
    out.push(direct(dest, "rf_publish", &[view, source]));
}

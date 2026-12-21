//! Return a scalar with owned text projections without exposing a stack
//! record. Each caller watch is armed before the next copy can fail.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::runtime_free) enum Layout {
    TextTextBool,
    IntText,
}

impl Layout {
    pub(super) fn text_count(self) -> usize {
        match self {
            Self::TextTextBool => 2,
            Self::IntText => 1,
        }
    }

    pub(super) fn text_lane(self, slot: usize) -> Option<usize> {
        match (self, slot) {
            (Self::TextTextBool, 0 | 1) => Some(slot),
            (Self::IntText, 1) => Some(0),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Plan {
    fields: BTreeMap<ValueId, (Layout, Vec<ValueId>, ValueId)>,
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
            let (layout, texts, scalar) = match elems.as_slice() {
                [a, c, flag]
                    if f.ty(*flag) == MirTy::Bool
                        && *kinds
                            == common::pack_word_kinds([
                                common::WORD_POINTER,
                                common::WORD_POINTER,
                                common::WORD_SCALAR,
                            ]) =>
                {
                    (Layout::TextTextBool, vec![*a, *c], *flag)
                }
                [code, text]
                    if f.ty(*code) == MirTy::I64
                        && *kinds
                            == common::pack_word_kinds([
                                common::WORD_SCALAR,
                                common::WORD_POINTER,
                            ]) =>
                {
                    (Layout::IntText, vec![*text], *code)
                }
                _ => continue,
            };
            if raw != object
                || uses[raw.index()] != 1
                || uses[dest.index()] != 1
                || texts.iter().any(|v| f.ty(*v) != MirTy::HeapRef)
                || !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==dest && more.is_empty())
            {
                continue;
            }
            // Protect temporaries during evaluation of later fields.
            for value in &texts {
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
            plan.fields.insert(*dest, (layout, texts, scalar));
        }
        plan
    }

    pub fn keeps(&self, dest: ValueId) -> bool {
        self.keeps.contains(&dest)
    }

    pub fn fields(&self, dest: ValueId) -> Option<(Layout, Vec<ValueId>, ValueId)> {
        self.fields.get(&dest).cloned()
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

// Scalar replacement of a projected pair selected between an optional
// success and a pure fallback. Project only in the proven success block.
// The fallback stores must completely initialize a drop-free scalar object.
pub(super) fn distribute_default(f: &mut MirFunc, registry: &Registry) -> Option<()> {
    let uses = |v| {
        f.blocks
            .iter()
            .map(|b| {
                b.insts
                    .iter()
                    .flat_map(|i| i.operands())
                    .chain(b.term.iter().flat_map(|t| t.uses()))
                    .filter(|x| *x == v)
                    .count()
            })
            .sum::<usize>()
    };
    for b in &f.blocks {
        let Some(Phi {
            dest,
            ty: MirTy::HeapRef,
            args,
        }) = b.insts.first()
        else {
            continue;
        };
        let [(yes, src), (no, fallback)] = args[..] else {
            continue;
        };
        let good = &f.blocks[yes.index()];
        let bad = &f.blocks[no.index()];
        if !matches!(good.insts.as_slice(),[Cast{dest,kind:MirCastKind::Word,to:MirTy::HeapRef,src:v}] if *dest==src && f.ty(*v)==MirTy::NicheOpt)
            || ![good, bad]
                .iter()
                .all(|p| matches!(p.term,Some(Terminator::Jump{dest}) if dest==b.id))
        {
            continue;
        }
        let [
            prefix @ ..,
            Alloc {
                dest: raw,
                kind:
                    MirAllocKind::Object {
                        type_id,
                        nfields: 2,
                    },
                kinds,
                elems,
            },
            GcBarrier {
                object,
                dest: obj,
                kind: MirGcKind::Safepoint,
            },
            HeapFieldStore {
                object: a,
                index: 0,
                value: x,
                scalar: true,
                owned: None,
                dest: sa,
            },
            HeapFieldStore {
                object: c,
                index: 1,
                value: y,
                scalar: true,
                owned: None,
                dest: sb,
            },
        ] = bad.insts.as_slice()
        else {
            continue;
        };
        if registry.has_drop(*type_id)
            || *kinds != common::pack_word_kinds([common::WORD_SCALAR; 2])
            || !elems.is_empty()
            || object != raw
            || *obj != fallback
            || a != obj
            || c != obj
            || uses(*raw) != 1
            || uses(*obj) != 3
            || uses(src) != 1
            || uses(*sa) != 0
            || uses(*sb) != 0
            || f.ty(*x) != MirTy::I64
            || f.ty(*y) != MirTy::I64
        {
            continue;
        }
        let mut loads = vec![];
        for i in f.blocks.iter().flat_map(|b| &b.insts) {
            if let ProductLoad {
                object,
                slot,
                dest: v,
            } = i
                && object == dest
                && *slot < 2
                && f.ty(*v) == MirTy::I64
            {
                loads.push((*v, *slot as usize));
            }
        }
        if loads.len() != uses(*dest) || loads.is_empty() {
            continue;
        }
        let id = b.id;
        let keep = prefix.len();
        let defaults = [*x, *y];
        let mut lanes = vec![];
        for (slot, default) in defaults.into_iter().enumerate() {
            let projected = fresh(&mut f.types);
            f.blocks[yes.index()].insts.push(ProductLoad {
                object: src,
                slot: slot as u32,
                dest: projected,
            });
            lanes.push(Phi {
                dest: fresh(&mut f.types),
                ty: MirTy::I64,
                args: vec![(yes, projected), (no, default)],
            });
        }
        for i in f.blocks.iter_mut().flat_map(|b| &mut b.insts) {
            if let Some(&(_, k)) = loads.iter().find(|(v, _)| *v == i.dest()) {
                *i = cleanup::copy(i.dest(), lanes[k].dest());
            }
        }
        f.blocks[no.index()].insts.truncate(keep);
        f.blocks[id.index()].insts.splice(..1, lanes);
        f.verify().ok()?;
        f.verify_dominance().ok()?;
        break;
    }
    Some(())
}

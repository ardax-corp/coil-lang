//! A local generator can transfer a scalar payload in the resume word.
//! The tag is the state at that particular suspension. Keep the original
//! body for handles passed to other code and for first-class step values.

use super::frame_words::ty_of;
use super::func::MirFunc;
use super::inst::{MirAllocKind, MirCastKind, MirConst, MirInst, Terminator, ValueId};
use super::native_capture::NativeBody;
use super::ty::MirTy;

use std::collections::{HashMap, HashSet};

/// A coroutine entry can be reached from multiple allocations, including
/// function-value wrappers. Change its convention only if every reference
/// is a creation site whose handle and step uses we can account for.
pub(super) fn specialize(bodies: &mut [NativeBody]) {
    let mut consumers = HashMap::new();
    for (i, body) in bodies.iter().enumerate() {
        let f = &body.mir;

        if f.debug_keep {
            continue;
        }
        for inst in f.blocks.iter().flat_map(|b| &b.insts) {
            if let MirInst::Alloc {
                dest,
                kind: MirAllocKind::Coro { target },
                ..
            } = inst
                && let Some(plan) = Consumer::analyze(f, *dest)
            {
                consumers.entry(*target).or_insert_with(Vec::new).push((i, *dest, plan));
            }
        }
    }
    if consumers.is_empty() {
        return;
    }
    let mut references = HashMap::new();
    for body in bodies.iter() {
        for target in body.mir.code_targets() {
            *references.entry(target).or_insert(0usize) += 1;
        }
    }
    for i in 0..bodies.len() {
        if let Some(target) = bodies[i].entry
            && let Some(sites) = consumers.remove(&target)
            && sites.len() == references[&target]
            && let Some(mir) = producer(&bodies[i].mir)
        {
            super::specialize::check_after(&mir, "generator producer");
            bodies[i].mir = mir;
            for (j, h, plan) in sites {
                plan.apply(&mut bodies[j].mir, h);
                super::specialize::check_after(&bodies[j].mir, "generator consumer");
            }
        }
    }
}

fn scalar(ty: MirTy) -> bool {
    matches!(ty, MirTy::I64 | MirTy::Bool | MirTy::F64)
}

fn producer(f: &MirFunc) -> Option<MirFunc> {
    if f.debug_keep || f.ret_ty != Some(MirTy::HeapRef) || f.ret_hi_ty.is_some() {
        return None;
    }
    let defs = f.defs();
    let mut remove = HashSet::new();
    let mut payloads = HashMap::new();
    let mut units = HashSet::new();
    let mut yields = false;
    for block in &f.blocks {
        let mut steps = vec![];
        for inst in &block.insts {
            if let MirInst::Yield { value, from, .. } = inst {
                if *from {
                    return None;
                }
                yields = true;
                steps.push((*value, 0));
            }
        }
        if let Terminator::Return { lo, hi, more } = block.term.as_ref()? {
            if hi.is_some() || !more.is_empty() {
                return None;
            }
            steps.push(((*lo)?, 1));
        }
        for (step, tag) in steps {
            let alloc = match defs.get(&step)?.1 {
                MirInst::GcBarrier { object, .. } => *object,
                _ => step,
            };
            let MirInst::Alloc {
                kind: MirAllocKind::Enum { tag: actual },
                elems,
                kinds,
                ..
            } = defs.get(&alloc)?.1
            else {
                return None;
            };
            let [v] = elems.as_slice() else { return None };
            if *actual != tag {
                return None;
            }
            if *kinds == common::PackedKinds::from(common::WORD_SCALAR) && scalar(ty_of(f, *v)) {
                payloads.insert(step, *v);
            } else if tag == 1 {
                // A unit completion has no data. Its tag alone is meaningful.
                let tuple = match defs.get(v)?.1 {
                    MirInst::GcBarrier { object, .. } => *object,
                    _ => *v,
                };
                if !matches!(defs.get(&tuple)?.1, MirInst::Alloc { kind: MirAllocKind::TUPLE, elems, .. } if elems.is_empty()) {
                    return None;
                }
                remove.extend([tuple, *v]);
                units.insert(step);
            } else {
                return None;
            }
            remove.extend([step, alloc]);
        }
    }
    if !yields {
        return None;
    }
    let mut g = f.clone();
    g.ret_ty = Some(MirTy::I64);
    g.ret_layout = crate::layout::MirLayout::Word;
    for block in &mut g.blocks {
        // Reuse the step's SSA name for its transport word. Word casts
        // preserve float bits and keep the runtime ABI integer-valued.
        let mut out = Vec::new();
        for inst in std::mem::take(&mut block.insts) {
            let dest = inst.dest();
            if !remove.contains(&dest) {
                out.push(inst);
            } else if units.contains(&dest) {
                g.types[dest.index()] = MirTy::I64;
                out.push(MirInst::Const { dest, c: MirConst::I64(0) });
            } else if let Some(&src) = payloads.get(&dest)
                && ty_of(f, src) != MirTy::I64
            {
                g.types[dest.index()] = MirTy::I64;
                out.push(MirInst::Cast {
                    dest,
                    kind: MirCastKind::Word,
                    to: MirTy::I64,
                    src,
                });
            }
        }
        block.insts = out;
    }
    // Reject shared allocations and any other use of the original objects.
    if g.blocks.iter().any(|b| {
        b.insts
            .iter()
            .filter(|i| !matches!(i, MirInst::Yield { .. }))
            .flat_map(MirInst::operands)
            .chain(b.term.iter().filter(|t| !matches!(t, Terminator::Return { .. })).flat_map(Terminator::uses))
            .any(|v| remove.contains(&v))
    }) {
        return None;
    }
    payloads.retain(|_, v| ty_of(f, *v) == MirTy::I64);
    g.replace_uses(&payloads);
    Some(g)
}

struct Consumer {
    steps: HashSet<ValueId>,
    payloads: HashMap<ValueId, ValueId>,
    matched: HashSet<ValueId>,
}

impl Consumer {
    fn analyze(f: &MirFunc, h: ValueId) -> Option<Self> {
        let mut steps = HashSet::new();
        for b in &f.blocks {
            for i in &b.insts {
                match i {
                    MirInst::ResumeCoro { dest, handle, send } if *handle == h && *send != Some(h) => {
                        steps.insert(*dest);
                    }
                    MirInst::DoneCoro { .. } | MirInst::FreeEarly { .. } | MirInst::ClearWord { .. } => {}
                    _ if i.operands().contains(&h) => return None,
                    _ => {}
                }
            }
            if b.term.as_ref()?.uses().any(|v| v == h) {
                return None;
            }
        }
        if steps.is_empty() {
            return None;
        }
        let mut payloads = HashMap::new();
        let mut matched = HashSet::new();
        for b in &f.blocks {
            for i in &b.insts {
                match i {
                    MirInst::MatchPayload { dest, scrutinee, index: 0 } if steps.contains(scrutinee) && scalar(ty_of(f, *dest)) => {
                        payloads.insert(*dest, *scrutinee);
                    }
                    _ if i.operands().iter().any(|v| steps.contains(v)) => return None,
                    _ => {}
                }
            }
            match b.term.as_ref()? {
                Terminator::JumpIfMatch { scrutinee, tag: 0 | 1, .. } if steps.contains(scrutinee) => {
                    matched.insert(*scrutinee);
                }
                t if t.uses().any(|v| steps.contains(&v)) => return None,
                _ => {}
            }
        }
        Some(Self { steps, payloads, matched })
    }

    fn apply(mut self, f: &mut MirFunc, h: ValueId) {
        let mut tags = HashMap::new();
        for b in &mut f.blocks {
            let mut out = Vec::with_capacity(b.insts.len());
            for i in std::mem::take(&mut b.insts) {
                let v = i.dest();
                if let Some(&src) = self.payloads.get(&v) {
                    let to = f.types[v.index()];
                    if to != MirTy::I64 {
                        self.payloads.remove(&v);
                        out.push(MirInst::Cast {
                            dest: v,
                            kind: MirCastKind::Word,
                            to,
                            src,
                        });
                    }
                    continue;
                }
                out.push(i);
                if self.steps.contains(&v) {
                    f.types[v.index()] = MirTy::I64;
                    f.scalar_words.insert(v);
                    if self.matched.contains(&v) {
                        let dest = ValueId(f.types.len() as u32);
                        f.types.push(MirTy::Bool);
                        tags.insert(v, dest);
                        out.push(MirInst::DoneCoro { dest, handle: h });
                    }
                }
            }
            b.insts = out;
        }
        for b in &mut f.blocks {
            if let Some(Terminator::JumpIfMatch {
                scrutinee,
                tag,
                taken,
                not_taken,
                ..
            }) = b.term
                && let Some(&cond) = tags.get(&scrutinee)
            {
                let (taken, not_taken) = if tag == 1 { (taken, not_taken) } else { (not_taken, taken) };
                b.term = Some(Terminator::Br { cond, taken, not_taken });
            }
        }
        f.replace_uses(&self.payloads);
    }
}

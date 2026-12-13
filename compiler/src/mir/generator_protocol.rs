//! A local generator can transfer a scalar payload in the resume word.
//! The tag is the state at that particular suspension. Keep the original
//! body for handles passed to other code and for first-class step values.

use super::frame_words::ty_of;
use super::func::MirFunc;
use super::inst::{MirAllocKind, MirCastKind, MirCmpOp, MirConst, MirInst, Terminator, ValueId};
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
                && local_resumes(f, *dest).is_some()
            {
                consumers.entry(*target).or_insert_with(Vec::new).push((i, *dest));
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
        {
            // The two directions are independent. An escaping step may
            // still have a scalar reply and vice versa.
            if let Some(plans) = sites.iter().map(|&(j, h)| sends(&bodies[j].mir, h)).collect::<Option<Vec<_>>>()
                && let Some(mir) = receiver(&bodies[i].mir, plans.iter().any(|plan| !plan.is_empty()))
            {
                bodies[i].mir = mir;
                for (&(j, _), plan) in sites.iter().zip(plans) {
                    let f = &mut bodies[j].mir;
                    f.replace_uses(&plan);
                    for block in &mut f.blocks {
                        block.insts.retain(|inst| !plan.contains_key(&inst.dest()));
                    }
                    super::specialize::check_after(f, "generator send");
                }
            }
            if let Some(plans) = sites
                .iter()
                .map(|&(j, h)| Consumer::analyze(&bodies[j].mir, local_resumes(&bodies[j].mir, h)?))
                .collect::<Option<Vec<_>>>()
                && let Some(mir) = producer(&bodies[i].mir)
            {
                super::specialize::check_after(&mir, "generator producer");
                bodies[i].mir = mir;
                for (&(j, h), plan) in sites.iter().zip(plans) {
                    plan.apply(&mut bodies[j].mir, h);
                    super::specialize::check_after(&bodies[j].mir, "generator consumer");
                }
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

fn local_resumes(f: &MirFunc, h: ValueId) -> Option<HashSet<ValueId>> {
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
    Some(steps)
}

impl Consumer {
    fn analyze(f: &MirFunc, steps: HashSet<ValueId>) -> Option<Self> {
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

    fn apply(self, f: &mut MirFunc, h: ValueId) {
        let mut tags = HashMap::new();
        for b in &mut f.blocks {
            let mut out = Vec::with_capacity(b.insts.len());
            for i in std::mem::take(&mut b.insts) {
                let v = i.dest();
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
        self.project(f, &tags, 1);
    }

    /// The tag bit means Returned for steps and None for replies.
    fn project(mut self, f: &mut MirFunc, tags: &HashMap<ValueId, ValueId>, true_tag: u32) {
        for b in &mut f.blocks {
            b.insts.retain_mut(|inst| {
                let dest = inst.dest();
                let Some(&src) = self.payloads.get(&dest) else { return true };
                let to = f.types[dest.index()];
                if to == MirTy::I64 {
                    return false;
                }
                self.payloads.remove(&dest);
                *inst = MirInst::Cast {
                    dest,
                    kind: MirCastKind::Word,
                    to,
                    src,
                };
                true
            });
            if let Some(Terminator::JumpIfMatch {
                scrutinee,
                tag,
                taken,
                not_taken,
                ..
            }) = b.term
                && let Some(&cond) = tags.get(&scrutinee)
            {
                let (taken, not_taken) = if tag == true_tag { (taken, not_taken) } else { (not_taken, taken) };
                b.term = Some(Terminator::Br { cond, taken, not_taken });
            }
        }
        f.replace_uses(&self.payloads);
    }
}

/// Only erase a fresh Some whose sole use is this resume. In particular
/// a nested option's pointer is never treated as scalar data.
fn sends(f: &MirFunc, h: ValueId) -> Option<HashMap<ValueId, ValueId>> {
    let defs = f.defs();
    let mut plan = HashMap::new();
    for inst in f.blocks.iter().flat_map(|b| &b.insts) {
        if let MirInst::ResumeCoro { handle, send: Some(v), .. } = inst
            && *handle == h
        {
            let MirInst::Alloc {
                kind: MirAllocKind::Enum { tag: 1 },
                elems,
                kinds,
                ..
            } = defs.get(v)?.1
            else {
                return None;
            };
            let [src] = elems.as_slice() else { return None };
            if *kinds != common::PackedKinds::from(common::WORD_SCALAR) || !scalar(f.ty(*src)) {
                return None;
            }
            plan.insert(*v, *src);
        }
    }
    for block in &f.blocks {
        for inst in &block.insts {
            if matches!(inst, MirInst::ResumeCoro { handle, .. } if *handle == h) {
                continue;
            }
            if inst.operands().iter().any(|v| plan.contains_key(v)) {
                return None;
            }
        }
        if block.term.as_ref()?.uses().any(|v| plan.contains_key(&v)) {
            return None;
        }
    }
    Some(plan)
}

/// Recognize the null test and None fill emitted by yield_reply. Keep
/// control flow intact, replacing the null test with the missing bit.
/// Only an option consumed by tag tests and scalar projections qualifies.
fn receiver(f: &MirFunc, has_sends: bool) -> Option<MirFunc> {
    if f.debug_keep {
        return None;
    }
    let defs = f.defs();
    let mut flags = HashMap::new();
    let mut replies = HashMap::new();
    let mut removed = HashSet::new();
    let mut private = HashSet::new();
    for b in &f.blocks {
        for inst in &b.insts {
            let MirInst::Yield { dest, from, receive, .. } = inst else { continue };
            if *from {
                return None;
            }
            if !receive {
                continue;
            }
            let Terminator::Br { cond, taken, not_taken } = b.term.as_ref()? else {
                return None;
            };
            let MirInst::Cmp {
                op: MirCmpOp::Eq, lhs, rhs, ..
            } = defs.get(cond)?.1
            else {
                return None;
            };
            if super::func::const_i64(&defs, *rhs) != Some(0) || !matches!(defs.get(lhs)?.1, MirInst::Cast { src, kind: MirCastKind::Word, .. } if src == dest)
            {
                return None;
            }
            let fill = f.block(*taken);
            if f.preds_of(*taken) != [b.id] || !matches!(fill.term, Some(Terminator::Jump { dest: d }) if d == *not_taken) {
                return None;
            }
            let [
                MirInst::Alloc {
                    dest: none,
                    kind: MirAllocKind::Enum { tag: 0 },
                    elems,
                    ..
                },
                MirInst::GcBarrier { dest: barrier, object, .. },
            ] = fill.insts.as_slice()
            else {
                return None;
            };
            if !elems.is_empty() || object != none {
                return None;
            }
            let phi = f.block(*not_taken).insts.iter().find_map(|i| match i {
                MirInst::Phi { dest: p, args, .. } if args.len() == 2 && args.contains(&(b.id, *dest)) && args.contains(&(*taken, *barrier)) => Some(*p),
                _ => None,
            })?;
            flags.insert(*dest, *cond);
            replies.insert(phi, *dest);
            removed.extend([*lhs, *cond, *none, *barrier, phi]);
            private.extend([*dest, *lhs, *none, *barrier]);
        }
    }
    if replies.is_empty() {
        // No yield reads the reply. A send still needs the runtime's
        // first-resume check, but its wrapper has no observer.
        return has_sends.then(|| f.clone());
    }
    let mut uses = Consumer::analyze(f, replies.keys().copied().collect())?;
    let mut g = f.clone();
    for b in &mut g.blocks {
        b.insts.retain(|i| !removed.contains(&i.dest()));
        for inst in &mut b.insts {
            if let MirInst::Yield { dest, missing, .. } = inst
                && let Some(&flag) = flags.get(dest)
            {
                *missing = Some(flag);
                g.types[dest.index()] = MirTy::I64;
                g.scalar_words.insert(*dest);
            }
        }
        // Reject any additional use of the raw pointer or fill objects.
        if b.insts
            .iter()
            .flat_map(MirInst::operands)
            .chain(b.term.iter().flat_map(Terminator::uses))
            .any(|v| private.contains(&v))
        {
            return None;
        }
    }
    let tags = replies.iter().map(|(&phi, raw)| (phi, flags[raw])).collect();
    for src in uses.payloads.values_mut() {
        *src = replies[src];
    }
    uses.project(&mut g, &tags, 0);
    super::specialize::check_after(&g, "generator reply");
    Some(g)
}

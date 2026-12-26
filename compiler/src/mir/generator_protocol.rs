//! A local generator can transfer a scalar or an owned reference in the resume word.
//! The tag is the state at that particular suspension. Keep the original
//! body for handles passed to other code and for first-class step values.
//! With wide words on, a fresh tuple it yields goes as its items instead:
//! one in the resume word and the rest in the yield area ([`split_tuples`]).

use super::frame_words::ty_of;
use super::func::MirFunc;
use super::inst::{MirAllocKind, MirCastKind, MirCmpOp, MirConst, MirInst, Terminator, ValueId};
use super::native_capture::NativeBody;
use super::ty::MirTy;
use crate::bodies::Label;

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

struct Site {
    caller: usize,
    handle: ValueId,
    steps: HashSet<ValueId>,
    forwarded: HashSet<ValueId>,
}

/// A coroutine entry can be reached from multiple allocations, including
/// function-value wrappers. Change its convention only if every reference
/// is a creation site whose handle and step uses we can account for.
pub(super) fn specialize(bodies: &mut [NativeBody], words: bool) {
    if !bodies.iter().any(|b| {
        b.mir.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(
                i,
                MirInst::Alloc {
                    kind: MirAllocKind::Coro { .. },
                    ..
                }
            )
        })
    }) {
        return;
    }
    let mut sites: HashMap<Label, Vec<Site>> = HashMap::default();
    let mut edges: HashMap<usize, Vec<usize>> = HashMap::default();
    let mut unknown = HashSet::default();
    let mut refs = HashMap::default();
    let entries: HashMap<_, _> = bodies.iter().enumerate().filter_map(|(i, b)| Some((b.entry?, i))).collect();
    for (i, body) in bodies.iter().enumerate() {
        let f = &body.mir;
        for target in f.code_targets() {
            *refs.entry(target).or_insert(0usize) += 1;
        }
        let mut delegates = HashSet::default();
        for inst in f.blocks.iter().flat_map(|b| &b.insts) {
            if let MirInst::Alloc {
                dest,
                kind: MirAllocKind::Coro { target },
                ..
            } = inst
                && !f.debug_keep
                && let Some(&child) = entries.get(target)
                && let Some(site) = local_site(f, i, *dest)
            {
                if !site.forwarded.is_empty() {
                    edges.entry(i).or_default().push(child);
                    edges.entry(child).or_default().push(i);
                    delegates.extend(site.forwarded.iter().copied());
                }
                sites.entry(*target).or_default().push(site);
            }
        }
        // An unknown child may still pass boxed steps straight through.
        if f.blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i, MirInst::Yield { from: true, dest, .. } if !delegates.contains(dest)))
        {
            unknown.insert(i);
        }
    }
    sites.retain(|target, uses| uses.len() == refs[target]);
    // yield from forwards the actual word unchanged. Plan the entire
    // connected component before changing any one producer or consumer.
    let mut visited = HashSet::default();
    for i in 0..bodies.len() {
        if !bodies[i].entry.is_some_and(|l| sites.contains_key(&l)) || !visited.insert(i) {
            continue;
        }
        let mut group = vec![i];
        let mut cursor = 0;
        while cursor < group.len() {
            let node = group[cursor];
            cursor += 1;
            for &next in edges.get(&node).into_iter().flatten() {
                if visited.insert(next) {
                    group.push(next);
                }
            }
        }
        if group
            .iter()
            .any(|&j| unknown.contains(&j) || bodies[j].mir.debug_keep || !bodies[j].entry.is_some_and(|l| sites.contains_key(&l)))
        {
            continue;
        }
        // Replies travel in the opposite direction. Either direction
        // can specialize even when the other one needs an object.
        specialize_sends(bodies, &sites, &group);
        for lane in [MirTy::I64, MirTy::HeapRef] {
            if specialize_group(bodies, &sites, &group, lane).is_some() {
                if lane == MirTy::HeapRef && words {
                    split_tuples(bodies, &sites, &group);
                }
                break;
            }
        }
    }
}

fn specialize_sends(bodies: &mut [NativeBody], sites: &HashMap<Label, Vec<Site>>, group: &[usize]) -> Option<()> {
    let mut plans = Vec::new();
    for &i in group {
        for site in sites.get(&bodies[i].entry?)? {
            let plan = sends(&bodies[site.caller].mir, site.handle)?;
            if !plan.is_empty() {
                plans.push((site.caller, plan));
            }
        }
    }
    let mut receivers = Vec::new();
    for &i in group {
        let f = &bodies[i].mir;
        if f.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(
                i,
                MirInst::Yield {
                    from: false,
                    receive: true,
                    ..
                }
            )
        }) {
            receivers.push((i, receiver(f)?));
        }
    }
    for (i, mir) in receivers {
        bodies[i].mir = mir;
    }
    for (j, plan) in plans {
        let f = &mut bodies[j].mir;
        f.replace_uses(&plan);
        for block in &mut f.blocks {
            block.insts.retain(|inst| !plan.contains_key(&inst.dest()));
        }
        super::specialize::check_after(f, "generator send");
    }
    Some(())
}

fn specialize_group(bodies: &mut [NativeBody], sites: &HashMap<Label, Vec<Site>>, group: &[usize], lane: MirTy) -> Option<()> {
    let mut producers = Vec::new();
    let mut consumers = Vec::new();
    for &i in group {
        let body = &bodies[i];
        let callers = sites.get(&body.entry?)?;
        producers.push((i, producer(&body.mir, lane)?));
        for site in callers {
            let plan = Consumer::analyze(&bodies[site.caller].mir, site.steps.clone(), lane)?;
            // A delegated completion has no local step tag test.
            if !plan.matched.is_disjoint(&site.forwarded) {
                return None;
            }
            consumers.push((site, plan));
        }
    }
    for (i, mir) in producers {
        super::specialize::check_after(&mir, "generator producer");
        bodies[i].mir = mir;
    }
    for (site, plan) in consumers {
        let f = &mut bodies[site.caller].mir;
        plan.apply(f, site.handle, lane);
        super::specialize::check_after(f, "generator consumer");
    }
    Some(())
}

/// A generator whose every yield is a fresh tuple of scalars and at most
/// one reference, and whose resumers only read the tuple's items, yields
/// the items instead: the reference (or the first item) in the resume
/// word and the others as `YieldWord`s, which each resumer reads back
/// with `ResumeWord`s right after its resume. Scalars only in the area:
/// it is no root, and needs no counts.
fn split_tuples(bodies: &mut [NativeBody], sites: &HashMap<Label, Vec<Site>>, group: &[usize]) -> Option<()> {
    let &[i] = group else { return None };
    let callers = sites.get(&bodies[i].entry?)?;
    if callers.iter().any(|s| !s.forwarded.is_empty()) {
        return None;
    }
    let f = &bodies[i].mir;
    let defs = f.defs();
    let mut shape: Option<Vec<MirTy>> = None;
    let mut tuples: HashMap<ValueId, Vec<ValueId>> = HashMap::default();
    let mut objects = HashSet::default();
    for inst in f.blocks.iter().flat_map(|b| &b.insts) {
        let MirInst::Yield { value, from, .. } = inst else { continue };
        if *from {
            return None;
        }
        let alloc = match defs.get(value)?.1 {
            MirInst::GcBarrier { object, .. } => *object,
            _ => *value,
        };
        let MirInst::Alloc {
            kind: MirAllocKind::TUPLE,
            elems,
            ..
        } = defs.get(&alloc)?.1
        else {
            return None;
        };
        if !(2..=1 + super::inst::MAX_YIELD_MORE).contains(&elems.len()) {
            return None;
        }
        let tys: Vec<MirTy> = elems.iter().map(|e| ty_of(f, *e)).collect();
        if tys.iter().any(|t| !scalar(*t) && *t != MirTy::HeapRef) || tys.iter().filter(|t| **t == MirTy::HeapRef).count() > 1 {
            return None;
        }
        if shape.get_or_insert_with(|| tys.clone()) != &tys {
            return None;
        }
        tuples.insert(*value, elems.clone());
        objects.extend([*value, alloc]);
    }
    let shape = shape?;
    // A completion carries nothing (its resumer reads no item from it).
    let mut units = HashSet::default();
    for b in &f.blocks {
        if let Terminator::Return { lo: Some(v), .. } = b.term.as_ref()? {
            let alloc = match defs.get(v)?.1 {
                MirInst::GcBarrier { object, .. } => *object,
                _ => *v,
            };
            if !matches!(defs.get(&alloc)?.1, MirInst::Alloc { kind: MirAllocKind::TUPLE, elems, .. } if elems.is_empty()) {
                return None;
            }
            units.extend([*v, alloc]);
        }
    }
    // The tuple is the yield's alone.
    for b in &f.blocks {
        for inst in &b.insts {
            let own = match inst {
                MirInst::Yield { .. } => true,
                MirInst::GcBarrier { dest, object, .. } => objects.contains(dest) && objects.contains(object),
                _ => false,
            };
            if !own && inst.operands().iter().any(|v| objects.contains(v)) {
                return None;
            }
        }
        if b.term.as_ref()?.uses().any(|v| objects.contains(&v)) {
            return None;
        }
    }
    let main = shape.iter().position(|t| *t == MirTy::HeapRef).unwrap_or(0);
    let lane = shape[main];
    let lane = if lane == MirTy::HeapRef { lane } else { MirTy::I64 };
    // Under a word lane the unit completion is a zero word.
    if lane == MirTy::I64
        && f.blocks.iter().any(|b| {
            b.insts
                .iter()
                .filter(|i| !matches!(i, MirInst::GcBarrier { dest, .. } if units.contains(dest)))
                .flat_map(MirInst::operands)
                .any(|v| units.contains(&v))
        })
    {
        return None;
    }
    // The area word of each item but the main one.
    let slots: Vec<Option<u8>> = {
        let mut next = 0u8;
        (0..shape.len())
            .map(|s| {
                (s != main).then(|| {
                    next += 1;
                    next
                })
            })
            .collect()
    };
    // Every resumer reads the step's items and nothing else.
    for site in callers {
        let g = &bodies[site.caller].mir;
        for b in &g.blocks {
            for inst in &b.insts {
                match inst {
                    MirInst::ProductLoad { object, slot, .. } if site.steps.contains(object) => {
                        if *slot as usize >= shape.len() {
                            return None;
                        }
                    }
                    _ if inst.operands().iter().any(|v| site.steps.contains(v)) => return None,
                    _ => {}
                }
            }
            if b.term.as_ref()?.uses().any(|v| site.steps.contains(&v)) {
                return None;
            }
        }
    }
    let f = &mut bodies[i].mir;
    f.ret_ty = Some(lane);
    for b in 0..f.blocks.len() {
        let mut out = Vec::new();
        if lane == MirTy::I64
            && let Some(Terminator::Return { lo: Some(v), .. }) = &mut f.blocks[b].term
        {
            let zero = ValueId(f.types.len() as u32);
            f.types.push(MirTy::I64);
            *v = zero;
            f.blocks[b].insts.push(MirInst::Const { dest: zero, c: MirConst::I64(0) });
        }
        for inst in std::mem::take(&mut f.blocks[b].insts) {
            let dest = inst.dest();
            if objects.contains(&dest) || (lane == MirTy::I64 && units.contains(&dest)) {
                continue;
            }
            if let MirInst::Yield { value, .. } = &inst
                && let Some(elems) = tuples.get(value)
            {
                for (s, &e) in elems.iter().enumerate() {
                    let Some(idx) = slots[s] else { continue };
                    let w = word(f, &mut out, e, MirTy::I64);
                    let dest = fresh(f, MirTy::Bool);
                    out.push(MirInst::YieldWord { dest, idx, value: w });
                }
                let w = word(f, &mut out, elems[main], lane);
                let mut inst = inst;
                if let MirInst::Yield { value, .. } = &mut inst {
                    *value = w;
                }
                out.push(inst);
                continue;
            }
            out.push(inst);
        }
        f.blocks[b].insts = out;
    }
    super::specialize::check_after(f, "generator tuple producer");
    for site in callers {
        let g = &mut bodies[site.caller].mir;
        let mut items: HashMap<ValueId, Vec<ValueId>> = HashMap::default();
        for b in 0..g.blocks.len() {
            let mut out = Vec::new();
            for inst in std::mem::take(&mut g.blocks[b].insts) {
                let dest = inst.dest();
                out.push(inst);
                if site.steps.contains(&dest) {
                    g.types[dest.index()] = lane;
                    if lane == MirTy::I64 {
                        g.scalar_words.insert(dest);
                    }
                    let words = slots
                        .iter()
                        .map(|slot| match slot {
                            Some(idx) => {
                                let w = fresh(g, MirTy::I64);
                                g.scalar_words.insert(w);
                                out.push(MirInst::ResumeWord { dest: w, idx: *idx });
                                w
                            }
                            None => dest,
                        })
                        .collect();
                    items.insert(dest, words);
                }
            }
            g.blocks[b].insts = out;
        }
        let mut uses = HashMap::default();
        for b in &mut g.blocks {
            b.insts.retain_mut(|inst| {
                let MirInst::ProductLoad { dest, object, slot } = *inst else { return true };
                let Some(words) = items.get(&object) else { return true };
                let src = words[slot as usize];
                let to = g.types[dest.index()];
                if to == g.types[src.index()] {
                    uses.insert(dest, src);
                    return false;
                }
                *inst = MirInst::Cast {
                    dest,
                    kind: MirCastKind::Word,
                    to,
                    src,
                };
                true
            });
        }
        g.replace_uses(&uses);
        super::specialize::check_after(g, "generator tuple consumer");
    }
    Some(())
}

fn fresh(f: &mut MirFunc, ty: MirTy) -> ValueId {
    let v = ValueId(f.types.len() as u32);
    f.types.push(ty);
    v
}

/// `v` as a word of type `to` (`MirTy::I64` or the reference itself).
fn word(f: &mut MirFunc, out: &mut Vec<MirInst>, v: ValueId, to: MirTy) -> ValueId {
    if ty_of(f, v) == to {
        return v;
    }
    let dest = fresh(f, to);
    out.push(MirInst::Cast {
        dest,
        kind: MirCastKind::Word,
        to,
        src: v,
    });
    dest
}

fn scalar(ty: MirTy) -> bool {
    matches!(ty, MirTy::I64 | MirTy::Bool | MirTy::F64)
}

fn producer(f: &MirFunc, lane: MirTy) -> Option<MirFunc> {
    if f.debug_keep || f.ret_ty != Some(MirTy::HeapRef) || f.ret_hi_ty.is_some() {
        return None;
    }
    let defs = f.defs();
    let mut remove = HashSet::default();
    let mut payloads = HashMap::default();
    let mut units = HashSet::default();
    let mut yields = false;
    for block in &f.blocks {
        let mut steps = vec![];
        for inst in &block.insts {
            if let MirInst::Yield { value, from, .. } = inst {
                yields = true;
                if !from {
                    steps.push((*value, 0));
                }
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
            if lane == MirTy::HeapRef {
                if *kinds != common::PackedKinds::from(common::WORD_POINTER) || f.ty(*v) != MirTy::HeapRef {
                    return None;
                }
                payloads.insert(step, *v);
            } else if *kinds == common::PackedKinds::from(common::WORD_SCALAR) && scalar(ty_of(f, *v)) {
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
    g.ret_ty = Some(lane);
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
                && ty_of(f, src) != lane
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
    payloads.retain(|_, v| ty_of(f, *v) == lane);
    g.replace_uses(&payloads);
    Some(g)
}

struct Consumer {
    steps: HashSet<ValueId>,
    payloads: HashMap<ValueId, ValueId>,
    matched: HashSet<ValueId>,
}

fn local_site(f: &MirFunc, caller: usize, h: ValueId) -> Option<Site> {
    let mut forwarded = HashSet::default();
    let mut handles = HashSet::from_iter([h]);
    for inst in f.blocks.iter().flat_map(|b| &b.insts) {
        if let MirInst::GcBarrier { dest, object, .. } = inst
            && *object == h
        {
            handles.insert(*dest);
        }
    }
    let mut steps = HashSet::default();
    for b in &f.blocks {
        for i in &b.insts {
            match i {
                MirInst::GcBarrier { object, .. } if *object == h => {}
                MirInst::Yield {
                    dest,
                    value,
                    from: true,
                    receive,
                    ..
                } if handles.contains(value) => {
                    forwarded.insert(*dest);
                    if *receive {
                        steps.insert(*dest);
                    }
                }
                MirInst::ResumeCoro { dest, handle, send } if *handle == h && !send.is_some_and(|v| handles.contains(&v)) => {
                    steps.insert(*dest);
                }
                MirInst::DoneCoro { .. } | MirInst::KeepAlive { .. } | MirInst::FreeEarly { .. } | MirInst::ClearWord { .. } => {}
                _ if i.operands().iter().any(|v| handles.contains(v)) => return None,
                _ => {}
            }
        }
        if b.term.as_ref()?.uses().any(|v| handles.contains(&v)) {
            return None;
        }
    }
    if steps.is_empty() && forwarded.is_empty() {
        return None;
    }
    Some(Site {
        caller,
        handle: h,
        steps,
        forwarded,
    })
}

impl Consumer {
    fn analyze(f: &MirFunc, steps: HashSet<ValueId>, lane: MirTy) -> Option<Self> {
        let mut payloads = HashMap::default();
        let mut matched = HashSet::default();
        for b in &f.blocks {
            for i in &b.insts {
                match i {
                    MirInst::MatchPayload { dest, scrutinee, index: 0 }
                        if steps.contains(scrutinee)
                            && (if lane == MirTy::HeapRef {
                                matches!(f.ty(*dest), MirTy::HeapRef | MirTy::I64)
                            } else {
                                scalar(ty_of(f, *dest))
                            }) =>
                    {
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

    fn apply(self, f: &mut MirFunc, h: ValueId, lane: MirTy) {
        let mut tags = HashMap::default();
        for b in &mut f.blocks {
            let mut out = Vec::with_capacity(b.insts.len());
            for i in std::mem::take(&mut b.insts) {
                let v = i.dest();
                out.push(i);
                if self.steps.contains(&v) {
                    f.types[v.index()] = lane;
                    if lane == MirTy::I64 {
                        f.scalar_words.insert(v);
                    }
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
                if to == f.types[src.index()] {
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
    let mut plan = HashMap::default();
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
fn receiver(f: &MirFunc) -> Option<MirFunc> {
    if f.debug_keep {
        return None;
    }
    let defs = f.defs();
    let mut flags = HashMap::default();
    let mut replies = HashMap::default();
    let mut removed = HashSet::default();
    let mut private = HashSet::default();
    for b in &f.blocks {
        for inst in &b.insts {
            let MirInst::Yield { dest, from, receive, .. } = inst else { continue };
            if *from || !receive {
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
    let mut uses = Consumer::analyze(f, replies.keys().copied().collect(), MirTy::I64)?;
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

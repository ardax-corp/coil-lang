//! A local generator can transfer a scalar or an owned reference in the resume word.
//! The tag is the state at that particular suspension. Handles are
//! followed through direct calls and returns ([`Trace`]); keep the original
//! body for handles that reach other code and for first-class step values.
//! A fresh tuple it yields goes as its items instead:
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
    /// The handle and its copies: barriers and copy-on-write shares of
    /// it (a handle is one object, so a share is the same handle).
    handles: HashSet<ValueId>,
    steps: HashSet<ValueId>,
    forwarded: HashSet<ValueId>,
}

/// A coroutine entry can be reached from multiple allocations, including
/// function-value wrappers. Change its convention only if every reference
/// is a creation site whose handle and step uses we can account for.
pub(super) fn specialize(bodies: &mut [NativeBody]) {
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
    let entries: HashMap<_, _> = bodies.iter().enumerate().filter_map(|(i, b)| Some((b.entry?, i))).collect();
    let mut refs = HashMap::default();
    let mut calls: HashMap<Label, Vec<(usize, ValueId, bool)>> = HashMap::default();
    let mut allocs: HashMap<Label, Vec<(usize, ValueId)>> = HashMap::default();
    for (i, body) in bodies.iter().enumerate() {
        let f = &body.mir;
        for target in f.code_targets() {
            *refs.entry(target).or_insert(0usize) += 1;
        }
        for inst in f.blocks.iter().flat_map(|b| &b.insts) {
            match inst {
                MirInst::Call { dest, dest_hi, target, .. } => {
                    calls.entry(*target).or_default().push((i, *dest, dest_hi.is_none()));
                }
                MirInst::Alloc {
                    dest,
                    kind: MirAllocKind::Coro { target },
                    ..
                } => allocs.entry(*target).or_default().push((i, *dest)),
                _ => {}
            }
        }
    }
    let mut sites: HashMap<Label, Vec<Site>> = HashMap::default();
    let mut edges: HashMap<usize, Vec<usize>> = HashMap::default();
    let mut delegates: HashMap<usize, HashSet<ValueId>> = HashMap::default();
    for (target, made) in &allocs {
        let Some(&child) = entries.get(target) else { continue };
        if made.len() != refs[target] {
            continue;
        }
        let mut t = Trace {
            bodies,
            entries: &entries,
            calls: &calls,
            seen: HashSet::default(),
            parts: Vec::new(),
            held: HashMap::default(),
            claims: HashMap::default(),
            returns: HashSet::default(),
        };
        if made.iter().any(|&(i, h)| t.trace(i, h).is_none()) || !t.accounted(&refs) {
            continue;
        }
        for site in &t.parts {
            if !site.forwarded.is_empty() {
                edges.entry(site.caller).or_default().push(child);
                edges.entry(child).or_default().push(site.caller);
                delegates.entry(site.caller).or_default().extend(site.forwarded.iter().copied());
            }
        }
        sites.insert(*target, t.parts);
    }
    // An unknown child may still pass boxed steps straight through.
    let mut unknown = HashSet::default();
    for (i, body) in bodies.iter().enumerate() {
        let known = delegates.get(&i);
        if body
            .mir
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|inst| matches!(inst, MirInst::Yield { from: true, dest, .. } if !known.is_some_and(|d| d.contains(dest))))
        {
            unknown.insert(i);
        }
    }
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
                if lane == MirTy::HeapRef {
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
            let plan = sends(&bodies[site.caller].mir, &site.handles)?;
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
/// it is no root, and needs no counts. A `yield from` forwards the area
/// with the word (the delegate's resume fills it, its own yield passes it
/// on), so a group joined by delegation splits as one.
fn split_tuples(bodies: &mut [NativeBody], sites: &HashMap<Label, Vec<Site>>, group: &[usize]) -> Option<()> {
    let mut shape: Option<Vec<MirTy>> = None;
    let mut plans = Vec::new();
    for &i in group {
        let plan = Producer::analyze(&bodies[i].mir, &mut shape)?;
        plans.push((i, plan));
    }
    let shape = shape?;
    let main = shape.iter().position(|t| *t == MirTy::HeapRef).unwrap_or(0);
    let lane = if shape[main] == MirTy::HeapRef { MirTy::HeapRef } else { MirTy::I64 };
    // Under a word lane the unit completion is a zero word: nothing may
    // read it, neither the body nor a delegator.
    if lane == MirTy::I64 && plans.iter().any(|(i, p)| p.reads_unit(&bodies[*i].mir)) {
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
    let mut consumers = Vec::new();
    for &i in group {
        for site in sites.get(&bodies[i].entry?)? {
            let g = &bodies[site.caller].mir;
            if lane == MirTy::I64 && site.forwarded.iter().any(|d| used(g, *d)) {
                return None;
            }
            let steps: HashSet<ValueId> = site.steps.difference(&site.forwarded).copied().collect();
            consumers.push((site.caller, Items::analyze(g, steps, shape.len())?, site.forwarded.clone()));
        }
    }
    for (i, plan) in plans {
        let f = &mut bodies[i].mir;
        plan.apply(f, lane, main, &slots);
        super::specialize::check_after(f, "generator tuple producer");
    }
    for (caller, items, forwarded) in consumers {
        let g = &mut bodies[caller].mir;
        if lane == MirTy::I64 {
            for d in forwarded {
                g.types[d.index()] = MirTy::I64;
                g.scalar_words.insert(d);
            }
        }
        items.apply(g, lane, main, &slots);
        super::specialize::check_after(g, "generator tuple consumer");
    }
    Some(())
}

/// Whether `v` has a use in `f`.
fn used(f: &MirFunc, v: ValueId) -> bool {
    f.blocks
        .iter()
        .any(|b| b.insts.iter().any(|i| i.operands().contains(&v)) || b.term.iter().flat_map(Terminator::uses).any(|u| u == v))
}

/// A body's tuple yields and unit completions.
struct Producer {
    tuples: HashMap<ValueId, Vec<ValueId>>,
    objects: HashSet<ValueId>,
    units: HashSet<ValueId>,
}

impl Producer {
    fn analyze(f: &MirFunc, shape: &mut Option<Vec<MirTy>>) -> Option<Self> {
        let defs = f.defs();
        let through = |v: &ValueId| -> Option<ValueId> {
            Some(match defs.get(v)?.1 {
                MirInst::GcBarrier { object, .. } => *object,
                _ => *v,
            })
        };
        let mut tuples = HashMap::default();
        let mut objects = HashSet::default();
        for inst in f.blocks.iter().flat_map(|b| &b.insts) {
            let MirInst::Yield { value, from: false, .. } = inst else { continue };
            let alloc = through(value)?;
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
        // A completion carries nothing (its resumer reads no item from it).
        let mut units = HashSet::default();
        for b in &f.blocks {
            if let Terminator::Return { lo: Some(v), .. } = b.term.as_ref()? {
                let alloc = through(v)?;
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
                    MirInst::Yield { from: false, .. } => true,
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
        Some(Self { tuples, objects, units })
    }

    /// Whether anything but its barrier and the return reads a unit.
    fn reads_unit(&self, f: &MirFunc) -> bool {
        f.blocks.iter().any(|b| {
            b.insts
                .iter()
                .filter(|i| !matches!(i, MirInst::GcBarrier { dest, .. } if self.units.contains(dest)))
                .flat_map(MirInst::operands)
                .any(|v| self.units.contains(&v))
        })
    }

    fn apply(self, f: &mut MirFunc, lane: MirTy, main: usize, slots: &[Option<u8>]) {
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
                if self.objects.contains(&dest) || (lane == MirTy::I64 && self.units.contains(&dest)) {
                    continue;
                }
                if let MirInst::Yield { from: true, receive: true, .. } = &inst
                    && lane == MirTy::I64
                {
                    f.types[dest.index()] = MirTy::I64;
                    f.scalar_words.insert(dest);
                }
                if let MirInst::Yield { value, from: false, .. } = &inst
                    && let Some(elems) = self.tuples.get(value)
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
    }
}

/// A resumer's steps and the words that carry one on: word casts and
/// phis of a step (the rest of their inputs constants), as a `match`
/// lowers. Each is read only for items.
struct Items {
    steps: HashSet<ValueId>,
    /// Steps and the values that carry one, in definition order.
    carried: Vec<ValueId>,
}

impl Items {
    fn analyze(f: &MirFunc, steps: HashSet<ValueId>, n: usize) -> Option<Self> {
        let defs = f.defs();
        let mut set = steps.clone();
        loop {
            let before = set.len();
            for inst in f.blocks.iter().flat_map(|b| &b.insts) {
                match inst {
                    MirInst::Cast { dest, kind: MirCastKind::Word, src, .. } if set.contains(src) => {
                        set.insert(*dest);
                    }
                    MirInst::Phi { dest, args, .. } if args.iter().any(|(_, v)| set.contains(v)) => {
                        set.insert(*dest);
                    }
                    _ => {}
                }
            }
            if set.len() == before {
                break;
            }
        }
        for b in &f.blocks {
            for inst in &b.insts {
                match inst {
                    MirInst::ProductLoad { object, slot, .. } if set.contains(object) => {
                        if *slot as usize >= n {
                            return None;
                        }
                    }
                    MirInst::Cast { kind: MirCastKind::Word, src, .. } if set.contains(src) => {}
                    MirInst::Phi { dest, args, .. } if set.contains(dest) => {
                        // A phi's other inputs are constants (the arm that
                        // carries no step).
                        if args
                            .iter()
                            .any(|(_, v)| !set.contains(v) && !matches!(defs.get(v).map(|d| d.1), Some(MirInst::Const { .. })))
                        {
                            return None;
                        }
                    }
                    _ if inst.operands().iter().any(|v| set.contains(v)) => return None,
                    _ => {}
                }
            }
            if b.term.as_ref()?.uses().any(|v| set.contains(&v)) {
                return None;
            }
        }
        let carried = f.blocks.iter().flat_map(|b| &b.insts).map(MirInst::dest).filter(|d| set.contains(d)).collect();
        Some(Self { steps, carried })
    }

    fn apply(self, g: &mut MirFunc, lane: MirTy, main: usize, slots: &[Option<u8>]) {
        // Each step's area words right after its resume.
        let mut words: HashMap<(ValueId, usize), ValueId> = HashMap::default();
        for b in 0..g.blocks.len() {
            let mut out = Vec::new();
            for inst in std::mem::take(&mut g.blocks[b].insts) {
                let dest = inst.dest();
                out.push(inst);
                if self.steps.contains(&dest) {
                    g.types[dest.index()] = lane;
                    if lane == MirTy::I64 {
                        g.scalar_words.insert(dest);
                    }
                    for (s, slot) in slots.iter().enumerate() {
                        let Some(idx) = slot else { continue };
                        let w = fresh(g, MirTy::I64);
                        g.scalar_words.insert(w);
                        out.push(MirInst::ResumeWord { dest: w, idx: *idx });
                        words.insert((dest, s), w);
                    }
                }
            }
            g.blocks[b].insts = out;
        }
        let carried: HashSet<ValueId> = self.carried.iter().copied().collect();
        let defs: HashMap<ValueId, MirInst> = g.blocks.iter().flat_map(|b| &b.insts).filter(|i| carried.contains(&i.dest())).map(|i| (i.dest(), i.clone())).collect();
        // A zero for the arms that carry no step.
        let zero = fresh(g, MirTy::I64);
        g.blocks[0].insts.insert(0, MirInst::Const { dest: zero, c: MirConst::I64(0) });
        // Casts carry their source's words; a phi gets a phi per word.
        let mut phis: Vec<(usize, MirInst)> = Vec::new();
        for &v in &self.carried {
            match &defs[&v] {
                MirInst::Cast { src, .. } => {
                    for s in 0..slots.len() {
                        if let Some(&w) = words.get(&(*src, s)) {
                            words.insert((v, s), w);
                        }
                    }
                }
                MirInst::Phi { .. } => {
                    for (s, slot) in slots.iter().enumerate() {
                        if slot.is_some() {
                            let w = fresh(g, MirTy::I64);
                            g.scalar_words.insert(w);
                            words.insert((v, s), w);
                        }
                    }
                }
                _ => {}
            }
        }
        for &v in &self.carried {
            let MirInst::Phi { args, .. } = &defs[&v] else { continue };
            let b = g.blocks.iter().position(|b| b.insts.iter().any(|i| i.dest() == v)).expect("the phi's block");
            for (s, slot) in slots.iter().enumerate() {
                if slot.is_none() {
                    continue;
                }
                let args = args.iter().map(|&(p, a)| (p, if carried.contains(&a) { words[&(a, s)] } else { zero })).collect();
                phis.push((b, MirInst::Phi { dest: words[&(v, s)], ty: MirTy::I64, args }));
            }
        }
        for (b, phi) in phis {
            g.blocks[b].insts.insert(0, phi);
        }
        // Under a word lane every carrier is a word, and a cast of one
        // is the word itself.
        let mut alias = HashMap::default();
        if lane == MirTy::I64 {
            for &v in &self.carried {
                g.types[v.index()] = MirTy::I64;
                g.scalar_words.insert(v);
            }
            for b in &mut g.blocks {
                b.insts.retain_mut(|inst| match inst {
                    MirInst::Cast { dest, src, .. } if carried.contains(dest) => {
                        alias.insert(*dest, *src);
                        false
                    }
                    MirInst::Phi { dest, ty, .. } if carried.contains(dest) => {
                        *ty = MirTy::I64;
                        true
                    }
                    _ => true,
                });
            }
        }
        // Items: the main one is the carrier itself.
        for b in &mut g.blocks {
            b.insts.retain_mut(|inst| {
                let MirInst::ProductLoad { dest, object, slot } = *inst else { return true };
                if !carried.contains(&object) {
                    return true;
                }
                let src = if slot as usize == main { object } else { words[&(object, slot as usize)] };
                let to = g.types[dest.index()];
                if to == g.types[src.index()] {
                    alias.insert(dest, src);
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
        // Resolve chains of aliases before replacing.
        let keys: Vec<ValueId> = alias.keys().copied().collect();
        for k in keys {
            let mut v = alias[&k];
            while let Some(&n) = alias.get(&v) {
                v = n;
            }
            alias.insert(k, v);
        }
        g.replace_uses(&alias);
    }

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

/// Follows one coroutine's handles across direct calls: into a callee
/// parameter that only ever receives this coroutine's handles, and back
/// out of a function whose every return is one of them.
struct Trace<'a> {
    bodies: &'a [NativeBody],
    entries: &'a HashMap<Label, usize>,
    calls: &'a HashMap<Label, Vec<(usize, ValueId, bool)>>,
    seen: HashSet<(usize, ValueId)>,
    /// The bodies that resume or delegate to a handle.
    parts: Vec<Site>,
    /// Every handle copy per body.
    held: HashMap<usize, HashSet<ValueId>>,
    /// Calls that pass a handle as argument `k` of a function.
    claims: HashMap<(Label, usize), usize>,
    /// Bodies that return a handle.
    returns: HashSet<usize>,
}

impl Trace<'_> {
    fn trace(&mut self, i: usize, h: ValueId) -> Option<()> {
        if !self.seen.insert((i, h)) {
            return Some(());
        }
        let f = &self.bodies[i].mir;
        if f.debug_keep {
            return None;
        }
        let (site, passed, returned) = local_site(f, i, h)?;
        self.held.entry(i).or_default().extend(site.handles.iter().copied());
        if !site.steps.is_empty() || !site.forwarded.is_empty() {
            self.parts.push(site);
        }
        for (target, k) in passed {
            let &j = self.entries.get(&target)?;
            let p = *self.bodies[j].mir.params.get(k)?;
            *self.claims.entry((target, k)).or_default() += 1;
            self.trace(j, p)?;
        }
        if returned && self.returns.insert(i) {
            let label = self.bodies[i].entry?;
            for &(c, dest, one) in self.calls.get(&label).into_iter().flatten() {
                if !one {
                    return None;
                }
                self.trace(c, dest)?;
            }
        }
        Some(())
    }

    /// Every call of a function that takes or returns a handle passes or
    /// receives one of this coroutine's, and nothing else reaches it.
    fn accounted(&self, refs: &HashMap<Label, usize>) -> bool {
        let direct = |l: &Label| self.calls.get(l).map_or(0, Vec::len);
        self.claims.iter().all(|((l, _), n)| *n == direct(l) && refs.get(l) == Some(n))
            && self.returns.iter().all(|&i| {
                let Some(l) = self.bodies[i].entry else { return false };
                let held = &self.held[&i];
                refs.get(&l).copied().unwrap_or(0) == direct(&l)
                    && self.bodies[i].mir.blocks.iter().all(|b| match &b.term {
                        Some(Terminator::Return { lo, hi: None, more }) => more.is_empty() && lo.is_some_and(|v| held.contains(&v)),
                        _ => true,
                    })
            })
    }
}

/// The handle's uses in one body, the functions it is passed to (callee,
/// argument) and whether the body returns it.
type Reach = (Site, Vec<(Label, usize)>, bool);

fn local_site(f: &MirFunc, caller: usize, h: ValueId) -> Option<Reach> {
    let mut forwarded = HashSet::default();
    let mut handles = HashSet::from_iter([h]);
    loop {
        let before = handles.len();
        for inst in f.blocks.iter().flat_map(|b| &b.insts) {
            match inst {
                MirInst::GcBarrier { dest, object, .. } if handles.contains(object) => {
                    handles.insert(*dest);
                }
                MirInst::Cow {
                    dest,
                    src,
                    unique: false,
                    field: None,
                } if handles.contains(src) => {
                    handles.insert(*dest);
                }
                _ => {}
            }
        }
        if handles.len() == before {
            break;
        }
    }
    let mut steps = HashSet::default();
    let mut passed = Vec::new();
    let mut returned = false;
    for b in &f.blocks {
        for i in &b.insts {
            match i {
                MirInst::GcBarrier { object, .. } if handles.contains(object) => {}
                MirInst::Cow {
                    dest,
                    unique: false,
                    field: None,
                    ..
                } if handles.contains(dest) => {}
                // A loop left early closes the generator.
                MirInst::HostInvoke {
                    native_id: common::CORO_CLOSE_ID,
                    ..
                } => {}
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
                MirInst::ResumeCoro { dest, handle, send } if handles.contains(handle) && !send.is_some_and(|v| handles.contains(&v)) => {
                    steps.insert(*dest);
                }
                MirInst::DoneCoro { .. } | MirInst::KeepAlive { .. } | MirInst::FreeEarly { .. } | MirInst::ClearWord { .. } => {}
                MirInst::Call { target, args, .. } => {
                    passed.extend(args.iter().enumerate().filter(|(_, a)| handles.contains(a)).map(|(k, _)| (*target, k)));
                }
                _ if i.operands().iter().any(|v| handles.contains(v)) => return None,
                _ => {}
            }
        }
        match b.term.as_ref()? {
            Terminator::Return { lo: Some(v), hi: None, more } if handles.contains(v) && more.is_empty() => returned = true,
            t if t.uses().any(|v| handles.contains(&v)) => return None,
            _ => {}
        }
    }
    if steps.is_empty() && forwarded.is_empty() && passed.is_empty() && !returned {
        return None;
    }
    Some((
        Site {
            caller,
            handle: h,
            handles,
            steps,
            forwarded,
        },
        passed,
        returned,
    ))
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
fn sends(f: &MirFunc, h: &HashSet<ValueId>) -> Option<HashMap<ValueId, ValueId>> {
    let defs = f.defs();
    let mut plan = HashMap::default();
    for inst in f.blocks.iter().flat_map(|b| &b.insts) {
        if let MirInst::ResumeCoro { handle, send: Some(v), .. } = inst
            && h.contains(handle)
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
            if matches!(inst, MirInst::ResumeCoro { handle, .. } if h.contains(handle)) {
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

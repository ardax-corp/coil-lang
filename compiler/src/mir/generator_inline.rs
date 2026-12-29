//! A generator read in the body that makes it needs no object: its body runs
//! in place, between the resumes that asked for a value (#3740).
//!
//! ```text
//! for x in upto(n) { f(x); }      i = 0;
//!                            →    while i < n { f(i); i = i + 1; }
//! ```
//!
//! The handle must stay in the body that allocates it: resumed, asked
//! whether it is done, closed. Each resume then becomes a jump into a copy
//! of the generator's body, each `yield` in it a jump back to what follows
//! the resume, with the yielded word as the resume's and the `yield` it
//! waits at in a state word. The next resume goes on behind that `yield`.
//! The values the generator keeps past a `yield` are values of the reading
//! body like any other: the count insertion, which runs after this, owns
//! them there.
//!
//! What follows from the states that can reach a point is decided here, not
//! at run time ([`Splice::flow`]):
//!
//! - a resume tests the state only among the `yield`s that can reach it;
//! - the code between a resume and the test that it is done is made twice,
//!   for a word yielded and for the end ([`Splice::part_at_done`],
//!   [`Splice::part_at_known`]);
//! - a loop's first resume enters the body from ahead of the loop
//!   ([`Splice::part_at_start`]).
//!
//! So a `for` over a generator with one `yield` keeps no state at all.
//!
//! What stays an object: a generator that delegates (`yield from`), has a
//! `defer` or a value with a `drop` (a loop left early runs those when the
//! generator is closed, in its frame's order), one whose jumps would give a
//! loop a second entry (no engine of ours but the native one takes that), and
//! a large one with more than one place that reads it.
//!
//! The rewritten body is built with values defined more than once, a
//! generator's by each copy of it, and put back into SSA form at the end
//! ([`Ssa`]).

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use super::func::{MirBlock, MirFunc};
use super::frame_words::ty_of;
use super::inline_scopes::InlineScopes;
use super::inst::{BlockId, MirAllocKind, MirCastKind, MirCmpOp, MirConst, MirInst, Terminator, ValueId};
use super::licm::Dominators;
use super::native_capture::NativeBody;
use super::ty::MirTy;
use crate::bodies::Label;
use crate::opt::OptimizeOptions;
use common::DebugLoc;

/// The most instructions copies of a generator add where another body still
/// needs the generator, or it is resumed at more than one place.
const MAX_COPIED: usize = 160;
/// The most instructions of a generator with a single reader.
const MAX_MOVED: usize = 4000;
/// The most `yield`s: a resume that several can reach tests for each in turn.
const MAX_YIELDS: usize = 12;
/// The most instructions made twice around a resume.
const MAX_PARTED: usize = 24;

/// `COIL_GEN_INLINE=0` keeps every generator an object, to test and measure
/// the state machines alone.
fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("COIL_GEN_INLINE").map_or(true, |v| v != "0"))
}

/// Run each generator whose handle never leaves the body that makes it in
/// that body. A body changed goes through the MIR passes again.
pub(super) fn inline(bodies: &mut [NativeBody], opts: &OptimizeOptions, scopes: Option<&InlineScopes>) {
    if !on() || !opts.mir_loop {
        return;
    }
    let coros = |f: &MirFunc| -> Vec<(ValueId, Label)> {
        f.blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|i| match i {
                MirInst::Alloc { dest, kind: MirAllocKind::Coro { target }, .. } => Some((*dest, *target)),
                _ => None,
            })
            .collect()
    };
    let entries: HashMap<Label, usize> = bodies.iter().enumerate().filter_map(|(i, b)| Some((b.entry?, i))).collect();
    let mut refs: HashMap<Label, usize> = HashMap::default();
    let mut makers = Vec::new();
    for (i, b) in bodies.iter().enumerate() {
        for t in b.mir.code_targets() {
            *refs.entry(t).or_default() += 1;
        }
        if !coros(&b.mir).is_empty() {
            makers.push(i);
        }
    }
    // A generator that reads another comes before what reads it.
    let mut order = Vec::new();
    let mut seen = HashSet::default();
    fn visit(i: usize, bodies: &[NativeBody], entries: &HashMap<Label, usize>, coros: &dyn Fn(&MirFunc) -> Vec<(ValueId, Label)>, seen: &mut HashSet<usize>, order: &mut Vec<usize>) {
        if !seen.insert(i) {
            return;
        }
        for (_, t) in coros(&bodies[i].mir) {
            if let Some(&j) = entries.get(&t) {
                visit(j, bodies, entries, coros, seen, order);
            }
        }
        order.push(i);
    }
    for &i in &makers {
        visit(i, bodies, &entries, &coros, &mut seen, &mut order);
    }
    for i in order {
        let mut changed = false;
        for (h, target) in coros(&bodies[i].mir) {
            let Some(&j) = entries.get(&target) else { continue };
            if i == j {
                continue;
            }
            let shared = refs.get(&target).is_some_and(|n| *n > 1);
            if let Some(f) = splice(&bodies[i].mir, h, &bodies[j], shared, scopes) {
                super::specialize::check_after(&f, "generator inline");
                bodies[i].mir = f;
                changed = true;
            }
        }
        if changed && super::native_capture::optimizable(&bodies[i].mir) {
            super::specialize::optimize_mir(&mut bodies[i].mir, opts);
        }
    }
}

/// `f` with the generator `body` it makes as `h` in place, if it may be.
fn splice(f: &MirFunc, h: ValueId, body: &NativeBody, shared: bool, scopes: Option<&InlineScopes>) -> Option<MirFunc> {
    let g = &body.mir;
    let sites = Sites::of(f, h)?;
    let size: usize = g.blocks.iter().map(|b| b.insts.len() + 1).sum();
    let copied = size * sites.resumes.len();
    if copied > if shared || sites.resumes.len() > 1 { MAX_COPIED } else { MAX_MOVED } || !fits(f, g) {
        return None;
    }
    let made = Splice::new(f, &sites, body, scopes)?;
    [true, false].into_iter().find_map(|part| made.clone().finish(part))
}

/// Whether `g`'s frame has nothing of its own that `f`'s lacks.
fn fits(f: &MirFunc, g: &MirFunc) -> bool {
    let plain = |f: &MirFunc| !f.debug_keep && !f.keep_lines && f.emit_refusal.is_none();
    let mut yields = 0;
    plain(f)
        && plain(g)
        && f.opaque_words == g.opaque_words
        && g.cleanup.is_none()
        && g.homes.is_empty()
        && g.ret_hi_ty.is_none()
        && g.preds_of(g.entry).is_empty()
        && f.preds_of(f.entry).is_empty()
        && g.types.iter().all(|t| zero_of(*t).is_some())
        && g.blocks.iter().all(|b| b.term.is_some())
        && g.blocks.iter().flat_map(|b| &b.insts).all(|i| match i {
            MirInst::Yield { from, .. } => {
                yields += 1;
                !from
            }
            // A value with a `drop`: closing the generator drops it.
            MirInst::KeepAlive { .. } | MirInst::HomeLoad { .. } | MirInst::HomeStore { .. } => false,
            _ => true,
        })
        && (1..=MAX_YIELDS).contains(&yields)
}

/// Where a body uses the handle of a generator it makes.
struct Sites {
    /// The handle and its barriers and shares.
    handles: HashSet<ValueId>,
    /// Each resume's block and place in it.
    resumes: Vec<(BlockId, usize)>,
}

impl Sites {
    /// `None` when the handle goes anywhere else.
    fn of(f: &MirFunc, h: ValueId) -> Option<Self> {
        let mut handles = HashSet::from_iter([h]);
        loop {
            let before = handles.len();
            for i in f.blocks.iter().flat_map(|b| &b.insts) {
                match i {
                    MirInst::GcBarrier { dest, object: src, .. } | MirInst::Cow { dest, src, unique: false, field: None } if handles.contains(src) => {
                        handles.insert(*dest);
                    }
                    _ => {}
                }
            }
            if handles.len() == before {
                break;
            }
        }
        let mut resumes = Vec::new();
        // The unit tokens of what goes: nothing may read them.
        let mut tokens = HashSet::default();
        for b in &f.blocks {
            for (at, i) in b.insts.iter().enumerate() {
                match i {
                    MirInst::GcBarrier { dest, .. } | MirInst::Cow { dest, .. } if handles.contains(dest) => {}
                    MirInst::ResumeCoro { handle, send, .. } if handles.contains(handle) && send.is_none_or(|v| !handles.contains(&v)) => resumes.push((b.id, at)),
                    MirInst::DoneCoro { handle, .. } if handles.contains(handle) => {}
                    MirInst::HostInvoke { dest, dest_hi: None, native_id: common::CORO_CLOSE_ID, args, .. } if args.iter().all(|a| handles.contains(a)) => {
                        tokens.insert(*dest);
                    }
                    MirInst::KeepAlive { dest, value } | MirInst::FreeEarly { dest, value, .. } | MirInst::ClearWord { dest, value } if handles.contains(value) => {
                        tokens.insert(*dest);
                    }
                    _ if i.operands().iter().any(|v| handles.contains(v)) => return None,
                    _ => {}
                }
            }
            if b.term.as_ref()?.uses().any(|v| handles.contains(&v)) {
                return None;
            }
        }
        let read = |v: &ValueId| tokens.contains(v);
        if resumes.is_empty() || f.blocks.iter().any(|b| b.insts.iter().any(|i| i.operands().iter().any(read)) || b.term.iter().flat_map(Terminator::uses).any(|v| read(&v))) {
            return None;
        }
        Some(Self { handles, resumes })
    }
}

/// A zero word of type `ty`: the constant, and whether a word cast of it.
fn zero_of(ty: MirTy) -> Option<(MirConst, bool)> {
    Some(match ty {
        MirTy::I64 => (MirConst::I64(0), false),
        MirTy::Bool => (MirConst::Bool(false), false),
        MirTy::F64 => (MirConst::f64(0.0), false),
        MirTy::HeapRef | MirTy::NicheOpt | MirTy::NicheRes | MirTy::MaybeObj => (MirConst::I64(0), true),
        _ => return None,
    })
}

/// Put a zero word of `v`'s type in `v`.
fn define_zero(f: &mut MirFunc, v: ValueId, out: &mut Vec<MirInst>) -> Option<()> {
    let to = ty_of(f, v);
    let (c, cast) = zero_of(to)?;
    if cast {
        let src = fresh(f, MirTy::I64);
        out.push(MirInst::Const { dest: src, c });
        out.push(MirInst::Cast { dest: v, kind: MirCastKind::Word, to, src });
    } else {
        out.push(MirInst::Const { dest: v, c });
    }
    Some(())
}

fn fresh(f: &mut MirFunc, ty: MirTy) -> ValueId {
    f.types.push(ty);
    ValueId(f.types.len() as u32 - 1)
}

fn new_block(f: &mut MirFunc, insts: Vec<MirInst>, term: Terminator) -> BlockId {
    let id = BlockId(f.blocks.len() as u32);
    let mut b = MirBlock::new(id);
    b.insts = insts;
    b.term = Some(term);
    f.blocks.push(b);
    id
}

/// What the body records about value `from` (of `src`) holds for `to` too.
fn note(f: &mut MirFunc, src: Option<&MirFunc>, from: ValueId, to: ValueId) {
    macro_rules! sets {
        ($($set:ident),*) => {$(
            if src.map_or(&f.$set, |s| &s.$set).contains(&from) {
                f.$set.insert(to);
            }
        )*};
    }
    sets!(pure_calls, invariant_loads, byte_loads, prefetch_loads, region_allocs, region_calls, steady_calls, bound_words, scalar_words, string_words);
}

/// A resume whose jump is still open: `block` ends where the generator goes
/// on, at the start of its copy or behind one of its `yield`s.
#[derive(Clone)]
struct Resume {
    block: BlockId,
    /// The start of its copy of the generator (`None`: a resume that sends a
    /// word cannot start one).
    start: Option<BlockId>,
    /// The block behind each `yield` of its copy.
    behind: Vec<BlockId>,
    /// What follows the resume, entered with a yielded word and at the end.
    after: BlockId,
    ended: BlockId,
    loc: DebugLoc,
}

/// The states, a bit each: not started, waiting at each `yield`, done.
type States = u32;

/// The rewritten body before it is in SSA form.
#[derive(Clone)]
struct Splice {
    f: MirFunc,
    /// The state word: which `yield` the generator waits at (from 1), 0
    /// before its first resume, [`Self::done`] past its end.
    state: ValueId,
    done: i64,
    /// The name every definition of a value defined more than once has:
    /// each use is by name.
    names: HashMap<ValueId, ValueId>,
    /// The state each of these words puts in the state word.
    sets: HashMap<ValueId, i64>,
    resumes: Vec<Resume>,
    /// The words that say whether the generator is done.
    asked: HashSet<ValueId>,
}

impl Splice {
    fn new(f: &MirFunc, sites: &Sites, body: &NativeBody, scopes: Option<&InlineScopes>) -> Option<Self> {
        let g = &body.mir;
        let yields: usize = g.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i, MirInst::Yield { .. })).count();
        let mut out = f.clone();
        let state = fresh(&mut out, MirTy::I64);
        out.scalar_words.insert(state);
        out.lengths_steady &= g.lengths_steady;
        let mut s = Self { f: out, state, done: yields as i64 + 1, names: HashMap::default(), sets: HashMap::default(), resumes: Vec::new(), asked: HashSet::default() };
        s.names.insert(state, state);
        // The generator's values, each under one name in every copy.
        let mut named: HashMap<ValueId, ValueId> = HashMap::default();
        for v in (0..g.types.len() as u32).map(ValueId) {
            let n = fresh(&mut s.f, g.ty(v));
            note(&mut s.f, Some(g), v, n);
            named.insert(v, n);
        }
        for n in named.values() {
            s.names.insert(*n, *n);
        }
        s.take_handle(sites, g, &named)?;
        for (k, &(b, at)) in sites.resumes.iter().enumerate() {
            // An earlier resume of the block cut it: this one is in the
            // last piece.
            let dest = f.block(b).insts[at].dest();
            s.resume_at(dest, body, &named, k, scopes)?;
        }
        Some(s)
    }

    /// Another definition of the value named `v`.
    fn again(&mut self, v: ValueId) -> ValueId {
        let ty = self.f.ty(v);
        let d = fresh(&mut self.f, ty);
        note(&mut self.f, None, v, d);
        self.names.insert(v, v);
        self.names.insert(d, v);
        d
    }

    /// The op that puts state `k` in the state word.
    fn set_state(&mut self, k: i64) -> MirInst {
        let dest = self.again(self.state);
        self.sets.insert(dest, k);
        MirInst::Const { dest, c: MirConst::I64(k) }
    }

    /// Drop the handle: where it was made, the state word and the
    /// generator's parameters start; where it was asked for its end, the
    /// state word is.
    fn take_handle(&mut self, sites: &Sites, g: &MirFunc, named: &HashMap<ValueId, ValueId>) -> Option<()> {
        for b in 0..self.f.blocks.len() {
            let mut out = Vec::new();
            for inst in std::mem::take(&mut self.f.blocks[b].insts) {
                match inst {
                    MirInst::Alloc { dest, elems, .. } if sites.handles.contains(&dest) => {
                        if elems.len() != g.params.len() {
                            return None;
                        }
                        for (p, a) in g.params.iter().zip(elems) {
                            let (p, to) = (named[p], g.ty(*p));
                            if ty_of(&self.f, a) == to {
                                // The one definition: the parameter is
                                // the argument under another name.
                                self.names.insert(p, a);
                                continue;
                            }
                            if !MirCastKind::Word.allows(ty_of(&self.f, a), to) {
                                return None;
                            }
                            out.push(MirInst::Cast { dest: p, kind: MirCastKind::Word, to, src: a });
                        }
                        let new = self.set_state(0);
                        out.push(new);
                    }
                    MirInst::GcBarrier { dest, .. } | MirInst::Cow { dest, .. } if sites.handles.contains(&dest) => {}
                    MirInst::DoneCoro { dest, handle } if sites.handles.contains(&handle) => {
                        let rhs = fresh(&mut self.f, MirTy::I64);
                        self.f.scalar_words.insert(rhs);
                        out.push(MirInst::Const { dest: rhs, c: MirConst::I64(self.done) });
                        out.push(MirInst::Cmp { dest, op: MirCmpOp::Eq, ty: MirTy::I64, lhs: self.state, rhs });
                        self.asked.insert(dest);
                    }
                    MirInst::HostInvoke { native_id: common::CORO_CLOSE_ID, ref args, .. } if args.iter().any(|a| sites.handles.contains(a)) => {
                        let over = self.set_state(self.done);
                        out.push(over);
                    }
                    MirInst::KeepAlive { value, .. } | MirInst::FreeEarly { value, .. } | MirInst::ClearWord { value, .. } if sites.handles.contains(&value) => {}
                    inst => out.push(inst),
                }
            }
            self.f.blocks[b].insts = out;
        }
        Some(())
    }

    /// Split the block of the resume that gives `dest` there, and put its
    /// copy of the generator between the two.
    fn resume_at(&mut self, dest: ValueId, body: &NativeBody, named: &HashMap<ValueId, ValueId>, copy: usize, scopes: Option<&InlineScopes>) -> Option<()> {
        let g = &body.mir;
        let is_it = |i: &MirInst| matches!(i, MirInst::ResumeCoro { dest: d, .. } if *d == dest);
        let (b, at) = self.f.blocks.iter().find_map(|b| Some((b.id, b.insts.iter().position(is_it)?)))?;
        let mut rest = self.f.block_mut(b).insts.split_off(at);
        let MirInst::ResumeCoro { send, .. } = rest.remove(0) else { return None };
        // The words of a tuple, right behind it.
        let mut words: Vec<(u8, ValueId)> = Vec::new();
        while let Some(MirInst::ResumeWord { dest, idx }) = rest.first() {
            words.push((*idx, *dest));
            rest.remove(0);
        }
        let loc = self.f.op_locs.get(&dest).or(self.f.value_locs.get(&dest)).copied().unwrap_or(DebugLoc::unknown());
        let term = self.f.block_mut(b).term.take()?;
        let term_loc = self.f.term_locs.remove(&b);
        let after = self.split(b, rest, term);
        if let Some(l) = term_loc {
            self.f.term_locs.insert(after, l);
        }
        let mut outer = Rescope { scopes, call: InlineScopeOf { callee: body.name.clone(), call: loc }, made: HashMap::default() };

        // This copy's definitions, blocks, and its yields' second halves.
        let mut defs: HashMap<ValueId, ValueId> = HashMap::default();
        for v in g.blocks.iter().flat_map(|b| &b.insts).flat_map(MirInst::dests) {
            let n = named[&v];
            let d = if copy == 0 { n } else { self.again(n) };
            defs.insert(v, d);
            for (locs, from) in [(&mut self.f.value_locs, &g.value_locs), (&mut self.f.op_locs, &g.op_locs)] {
                if let Some(&l) = from.get(&v) {
                    locs.insert(d, outer.of(l));
                }
            }
        }
        let blocks: Vec<BlockId> = g.blocks.iter().map(|_| new_block(&mut self.f, Vec::new(), Terminator::Unreachable)).collect();
        let to = |b: BlockId| blocks[b.index()];
        let use_of = |v: ValueId| named[&v];
        // The last piece of each block: what a φ comes from.
        let mut ends: HashMap<BlockId, BlockId> = HashMap::default();
        let mut behind = Vec::new();
        for gb in &g.blocks {
            let mut here = to(gb.id);
            let mut out = Vec::new();
            let mut given: HashMap<u8, ValueId> = HashMap::default();
            let term_loc = g.term_locs.get(&gb.id).map(|&l| outer.of(l));
            for inst in &gb.insts {
                match inst {
                    MirInst::YieldWord { idx, value, .. } => {
                        given.insert(*idx, use_of(*value));
                    }
                    MirInst::Yield { dest: sent, missing, value, .. } => {
                        behind.push(BlockId(0));
                        let k = behind.len();
                        self.give(here, out, Some(use_of(*value)), std::mem::take(&mut given), k as i64, (dest, &words, after))?;
                        // Behind it, the word a resume sent.
                        out = Vec::new();
                        let (d, flag) = (defs[sent], missing.map(|m| defs[&m]));
                        match send {
                            Some(v) => self.copy(&mut out, d, v)?,
                            None => define_zero(&mut self.f, d, &mut out)?,
                        }
                        if let Some(flag) = flag {
                            let c = match ty_of(&self.f, flag) {
                                MirTy::Bool => MirConst::Bool(send.is_none()),
                                MirTy::I64 => MirConst::I64(i64::from(send.is_none())),
                                _ => return None,
                            };
                            out.push(MirInst::Const { dest: flag, c });
                        }
                        here = new_block(&mut self.f, Vec::new(), Terminator::Unreachable);
                        behind[k - 1] = here;
                    }
                    _ => {
                        let mut inst = inst.clone();
                        inst.rewrite_dests(|d| defs[&d]);
                        inst.rewrite_values(use_of);
                        out.push(inst);
                    }
                }
            }
            match gb.term.as_ref()? {
                Terminator::Return { lo, .. } => {
                    self.give(here, out, lo.map(use_of), HashMap::default(), self.done, (dest, &words, after))?;
                }
                term => {
                    let mut term = term.clone();
                    term.rewrite_values(use_of);
                    match &mut term {
                        Terminator::Jump { dest } => *dest = to(*dest),
                        Terminator::Br { taken, not_taken, .. } | Terminator::JumpIfMatch { taken, not_taken, .. } => {
                            *taken = to(*taken);
                            *not_taken = to(*not_taken);
                        }
                        _ => {}
                    }
                    let block = self.f.block_mut(here);
                    block.insts = out;
                    block.term = Some(term);
                    if let Some(l) = term_loc {
                        self.f.term_locs.insert(here, l);
                    }
                }
            }
            ends.insert(gb.id, here);
        }
        for &b in &blocks {
            for inst in &mut self.f.block_mut(b).insts {
                if let MirInst::Phi { args, .. } = inst {
                    for (from, _) in args.iter_mut() {
                        *from = ends[from];
                    }
                }
            }
        }
        self.resumes.push(Resume { block: b, start: send.is_none().then(|| to(g.entry)), behind, after, ended: after, loc });
        Some(())
    }

    /// `insts` and `term` as a block of their own, the end of `b` until now.
    fn split(&mut self, b: BlockId, insts: Vec<MirInst>, term: Terminator) -> BlockId {
        let succs = term.succs();
        let new = new_block(&mut self.f, insts, term);
        for t in succs {
            for inst in &mut self.f.block_mut(t).insts {
                if let MirInst::Phi { args, .. } = inst {
                    for (from, _) in args.iter_mut().filter(|(from, _)| *from == b) {
                        *from = new;
                    }
                }
            }
        }
        new
    }

    /// `d` is the word `v`, cast when their types differ.
    fn copy(&self, out: &mut Vec<MirInst>, d: ValueId, v: ValueId) -> Option<()> {
        let (from, to) = (ty_of(&self.f, v), ty_of(&self.f, d));
        // A cast to the type it has, which no body keeps, is a copy:
        // [`Ssa::run`] reads through it.
        (from == to || MirCastKind::Word.allows(from, to)).then(|| out.push(MirInst::Cast { dest: d, kind: MirCastKind::Word, to, src: v }))
    }

    /// End the piece `here` (its ops `out`) of the generator with `value`
    /// and the area words `given` for the resume, the generator then in
    /// state `k`: a jump to what follows the resume.
    fn give(&mut self, here: BlockId, mut out: Vec<MirInst>, value: Option<ValueId>, given: HashMap<u8, ValueId>, k: i64, (dest, words, after): (ValueId, &[(u8, ValueId)], BlockId)) -> Option<()> {
        for (d, v) in [(dest, value)].into_iter().chain(words.iter().map(|(i, d)| (*d, given.get(i).copied()))) {
            let d = self.again(d);
            match v {
                Some(v) => self.copy(&mut out, d, v)?,
                None => define_zero(&mut self.f, d, &mut out)?,
            }
        }
        let at = self.set_state(k);
        out.push(at);
        let block = self.f.block_mut(here);
        block.insts = out;
        block.term = Some(Terminator::Jump { dest: after });
        Some(())
    }

    fn bit(&self, k: i64) -> States {
        1 << k
    }

    /// The states the generator may be in at the end of each block, by what
    /// can reach it.
    fn flow(&self) -> Vec<States> {
        let n = self.f.blocks.len();
        let resumes: HashMap<BlockId, &Resume> = self.resumes.iter().map(|r| (r.block, r)).collect();
        let mut at_end: Vec<Option<States>> = vec![None; n];
        let mut work = vec![(self.f.entry, 0)];
        while let Some((b, on_entry)) = work.pop() {
            let block = self.f.block(b);
            let set = block.insts.iter().rev().find_map(|i| self.sets.get(&i.dest()));
            let now = set.map_or(on_entry, |&k| self.bit(k)) | at_end[b.index()].unwrap_or(0);
            if at_end[b.index()] == Some(now) {
                continue;
            }
            at_end[b.index()] = Some(now);
            if let Some(r) = resumes.get(&b) {
                if now & self.bit(0) != 0
                    && let Some(start) = r.start
                {
                    work.push((start, now));
                }
                work.extend(r.behind.iter().enumerate().filter(|(k, _)| now & self.bit(*k as i64 + 1) != 0).map(|(_, &to)| (to, now)));
            } else {
                work.extend(block.term.iter().flat_map(Terminator::successors).map(|t| (t, now)));
            }
        }
        at_end.into_iter().map(|s| s.unwrap_or(0)).collect()
    }

    /// A copy of block `b` with definitions of its own.
    fn copy_block(&mut self, b: BlockId) -> BlockId {
        let mut insts = self.f.block(b).insts.clone();
        let mut own: HashMap<ValueId, ValueId> = HashMap::default();
        for inst in &mut insts {
            for d in inst.dests() {
                let name = self.names.get(&d).copied().unwrap_or(d);
                let new = self.again(name);
                if let Some(&k) = self.sets.get(&d) {
                    self.sets.insert(new, k);
                }
                if self.asked.contains(&d) {
                    self.asked.insert(new);
                }
                for locs in [&mut self.f.value_locs, &mut self.f.op_locs] {
                    if let Some(&l) = locs.get(&d) {
                        locs.insert(new, l);
                    }
                }
                own.insert(d, new);
            }
            inst.rewrite_dests(|d| own[&d]);
        }
        let term = self.f.block(b).term.clone().unwrap_or(Terminator::Unreachable);
        let succs = term.succs();
        let new = new_block(&mut self.f, insts, term);
        if let Some(&l) = self.f.term_locs.get(&b) {
            self.f.term_locs.insert(new, l);
        }
        for t in succs {
            for inst in &mut self.f.block_mut(t).insts {
                if let MirInst::Phi { args, .. } = inst
                    && let Some(&(_, v)) = args.iter().find(|(from, _)| *from == b)
                {
                    args.push((new, v));
                }
            }
        }
        new
    }

    /// What follows a resume and branches on whether the generator is done:
    /// one copy for a yielded word, one for the end.
    fn part_at_done(&mut self) {
        for r in 0..self.resumes.len() {
            let b = self.resumes[r].after;
            let block = self.f.block(b);
            if block.insts.len() > MAX_PARTED || self.resumes.iter().any(|r| r.block == b) {
                continue;
            }
            let Some(Terminator::Br { cond, taken, not_taken }) = block.term else { continue };
            // Asked here, of the state this resume left.
            if taken == not_taken
                || !block.insts.iter().any(|i| i.dest() == cond && self.asked.contains(&cond))
                || block.insts.iter().any(|i| self.sets.contains_key(&i.dest()))
            {
                continue;
            }
            let ended = self.copy_block(b);
            self.settle(ended, taken, not_taken);
            self.settle(b, not_taken, taken);
            self.resumes[r].ended = ended;
            // The ways out of the generator that end it.
            for b in &mut self.f.blocks {
                if b.id != ended
                    && matches!(b.term, Some(Terminator::Jump { dest }) if dest == self.resumes[r].after)
                    && b.insts.last().is_some_and(|i| self.sets.get(&i.dest()) == Some(&self.done))
                {
                    b.term = Some(Terminator::Jump { dest: ended });
                }
            }
        }
    }

    /// Where the ways on from the generator's end meet those from a yielded
    /// word, at a branch they decide (`(resume g).expect_yield()` tests a tag
    /// that says which it was): one copy for each, and no test.
    fn part_at_known(&mut self) {
        let mut left = MAX_PARTED;
        'again: loop {
            let at_end = self.flow();
            let over = self.bit(self.done);
            let consts = self.consts();
            for b in (0..self.f.blocks.len() as u32).map(BlockId) {
                let block = self.f.block(b);
                let Some(Terminator::Br { cond, taken, not_taken }) = block.term else { continue };
                if taken == not_taken || block.insts.len() > left || !self.copies_alone(b) {
                    continue;
                }
                let ways = self.f.preds_of(b);
                let (end, on): (Vec<BlockId>, Vec<BlockId>) = ways.into_iter().filter(|p| at_end[p.index()] != 0).partition(|p| at_end[p.index()] == over);
                if end.is_empty() || on.is_empty() || on.iter().any(|p| at_end[p.index()] & over != 0) {
                    continue;
                }
                let known = |from: &[BlockId]| Self::outcome(&block.insts, cond, from, &consts);
                let (at_end, going) = (known(&end), known(&on));
                if at_end.is_none() && going.is_none() {
                    continue;
                }
                left -= block.insts.len();
                let copy = self.part(b, &end);
                for (b, outcome) in [(copy, at_end), (b, going)] {
                    let Some(yes) = outcome else { continue };
                    let (to, not) = if yes { (taken, not_taken) } else { (not_taken, taken) };
                    self.settle(b, to, not);
                }
                continue 'again;
            }
            return;
        }
    }

    /// The number each value defined once by a constant is.
    fn consts(&self) -> HashMap<ValueId, i64> {
        self.f
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| !self.names.contains_key(&i.dest()))
            .filter_map(|i| match i {
                MirInst::Const { dest, c: MirConst::I64(k) } => Some((*dest, *k)),
                MirInst::Const { dest, c: MirConst::Bool(k) } => Some((*dest, i64::from(*k))),
                _ => None,
            })
            .collect()
    }

    /// Whether `cond`, which the block `insts` branches on, is the same on
    /// each way in from `from`, and what: a φ of constants, or one compared
    /// with a constant.
    fn outcome(insts: &[MirInst], cond: ValueId, from: &[BlockId], consts: &HashMap<ValueId, i64>) -> Option<bool> {
        let word = |v: ValueId| -> Option<i64> {
            if let Some(&k) = consts.get(&v) {
                return Some(k);
            }
            let Some(MirInst::Phi { args, .. }) = insts.iter().find(|i| i.dest() == v) else { return None };
            let mut words = from.iter().map(|p| args.iter().find(|(b, _)| b == p).and_then(|(_, a)| consts.get(a).copied()));
            let first = words.next()??;
            words.all(|w| w == Some(first)).then_some(first)
        };
        match insts.iter().find(|i| i.dest() == cond)? {
            MirInst::Cmp { op, ty: MirTy::I64 | MirTy::Bool, lhs, rhs, .. } => {
                let (l, r) = (word(*lhs)?, word(*rhs)?);
                match op {
                    MirCmpOp::Eq => Some(l == r),
                    MirCmpOp::Ne => Some(l != r),
                    _ => None,
                }
            }
            MirInst::Phi { .. } => word(cond).map(|k| k != 0),
            _ => None,
        }
    }

    /// Whether a second copy of `b` changes nothing but the code's size: it
    /// neither moves the generator on nor is a resume's place.
    fn copies_alone(&self, b: BlockId) -> bool {
        !self.f.block(b).insts.iter().any(|i| self.sets.contains_key(&i.dest())) && !self.resumes.iter().any(|r| r.block == b)
    }

    /// Block `b` goes to `to`, which its branch chose over `not`.
    fn settle(&mut self, b: BlockId, to: BlockId, not: BlockId) {
        self.f.block_mut(b).term = Some(Terminator::Jump { dest: to });
        for inst in &mut self.f.block_mut(not).insts {
            if let MirInst::Phi { args, .. } = inst {
                args.retain(|(from, _)| *from != b);
            }
        }
    }

    /// A copy of `b` for the ways in from `from`, which it takes off `b`.
    fn part(&mut self, b: BlockId, from: &[BlockId]) -> BlockId {
        let copy = self.copy_block(b);
        for &p in from {
            super::byte_scan::retarget(&mut self.f, p, b, copy);
        }
        for (b, takes) in [(b, false), (copy, true)] {
            for inst in &mut self.f.block_mut(b).insts {
                if let MirInst::Phi { args, .. } = inst {
                    args.retain(|(p, _)| from.contains(p) == takes);
                }
            }
        }
        copy
    }

    /// Where the ways on to a resume from ahead of the first one meet those
    /// from behind it (a loop's head), a copy of the code between the two
    /// for the first: the loop then tests no state for it.
    fn part_at_start(&mut self) {
        let mut left = 2 * MAX_PARTED;
        'again: loop {
            let at_end = self.flow();
            let new = self.bit(0);
            let ahead = self.ahead_of_resumes();
            for b in ahead {
                let block = self.f.block(b);
                if block.insts.len() > left || block.insts.iter().any(|i| self.sets.contains_key(&i.dest())) {
                    continue;
                }
                let mut ways = self.f.preds_of(b);
                ways.retain(|p| at_end[p.index()] != 0);
                let (first, later): (Vec<BlockId>, Vec<BlockId>) = ways.into_iter().partition(|p| at_end[p.index()] == new);
                if first.is_empty() || later.is_empty() || later.iter().any(|p| at_end[p.index()] & new != 0) {
                    continue;
                }
                left -= block.insts.len();
                let copy = self.part(b, &first);
                if let Some(r) = self.resumes.iter().find(|r| r.block == b).cloned() {
                    self.resumes.push(Resume { block: copy, ..r });
                }
                continue 'again;
            }
            return;
        }
    }

    /// The blocks a resume follows with nothing between that moves the
    /// generator on, in block order.
    fn ahead_of_resumes(&self) -> Vec<BlockId> {
        let preds = self.f.preds();
        let mut seen: HashSet<BlockId> = HashSet::default();
        let mut work: Vec<BlockId> = self.resumes.iter().filter(|r| r.start.is_some()).map(|r| r.block).collect();
        while let Some(b) = work.pop() {
            if seen.insert(b) && !self.f.block(b).insts.iter().any(|i| self.sets.contains_key(&i.dest())) {
                work.extend(preds[b.index()].iter().copied().filter(|p| !self.resumes.iter().any(|r| r.block == *p)));
            }
        }
        let mut out: Vec<BlockId> = seen.into_iter().collect();
        out.sort();
        out
    }

    /// Close each resume's jump over the states that can reach it, and put
    /// the body in SSA form. `None` when a loop would have two entries.
    fn finish(mut self, part: bool) -> Option<MirFunc> {
        self.part_at_done();
        self.part_at_known();
        if part {
            self.part_at_start();
        }
        let at_end = self.flow();
        for r in self.resumes.clone() {
            let states = at_end[r.block.index()];
            let mut ways: Vec<(i64, BlockId)> = Vec::new();
            for k in 0..=self.done {
                if states & self.bit(k) == 0 {
                    continue;
                }
                ways.push((k, match k {
                    0 => match r.start {
                        Some(b) => b,
                        None => self.refuse(1, r.loc),
                    },
                    k if k == self.done => self.refuse(0, r.loc),
                    k => r.behind[k as usize - 1],
                }));
            }
            // Test for the last ones first: a loop goes round there.
            let mut here = r.block;
            while ways.len() > 1 {
                let (k, to) = ways.remove(0);
                let next = new_block(&mut self.f, Vec::new(), Terminator::Unreachable);
                let (rhs, cond) = (fresh(&mut self.f, MirTy::I64), fresh(&mut self.f, MirTy::Bool));
                self.f.scalar_words.insert(rhs);
                let lhs = self.state;
                let block = self.f.block_mut(here);
                block.insts.push(MirInst::Const { dest: rhs, c: MirConst::I64(k) });
                block.insts.push(MirInst::Cmp { dest: cond, op: MirCmpOp::Eq, ty: MirTy::I64, lhs, rhs });
                block.term = Some(Terminator::Br { cond, taken: to, not_taken: next });
                here = next;
            }
            self.f.block_mut(here).term = Some(match ways.first() {
                Some(&(_, to)) => Terminator::Jump { dest: to },
                None => Terminator::Unreachable,
            });
        }
        let layout = reducible_order(&self.f)?;
        // One name each for a parameter and its argument.
        let names: HashMap<ValueId, ValueId> = self.names.iter().map(|(&d, &n)| (d, super::func::resolve(&self.names, n))).collect();
        self.f.relayout(&layout);
        Ssa::new(&self.f, names).run(&mut self.f).then_some(self.f)
    }

    /// The block a resume of a generator that is done (`why` 0), or one that
    /// sends a word to a generator that has not started (1), panics in.
    fn refuse(&mut self, why: i64, loc: DebugLoc) -> BlockId {
        let (arg, dest) = (fresh(&mut self.f, MirTy::I64), fresh(&mut self.f, MirTy::I64));
        self.f.scalar_words.extend([arg, dest]);
        self.f.value_locs.insert(dest, loc);
        self.f.op_locs.insert(dest, loc);
        let insts = vec![
            MirInst::Const { dest: arg, c: MirConst::I64(why) },
            MirInst::HostInvoke { dest, dest_hi: None, native_id: common::CORO_REFUSE_ID, layout: 0, args: vec![arg] },
        ];
        new_block(&mut self.f, insts, Terminator::Unreachable)
    }
}

/// The blocks the entry reaches, each after all that comes before it but a
/// loop's way back, when every loop has one entry.
fn reducible_order(f: &MirFunc) -> Option<Vec<BlockId>> {
    let n = f.blocks.len();
    let succs = |b: BlockId| f.block(b).term.iter().flat_map(Terminator::successors).collect::<Vec<_>>();
    let mut order = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    seen[f.entry.index()] = true;
    let mut stack = vec![(f.entry, succs(f.entry))];
    while let Some((b, left)) = stack.last_mut() {
        match left.pop() {
            Some(t) if !std::mem::replace(&mut seen[t.index()], true) => stack.push((t, succs(t))),
            Some(_) => {}
            None => {
                order.push(*b);
                stack.pop();
            }
        }
    }
    order.reverse();
    let mut at = vec![usize::MAX; n];
    for (i, b) in order.iter().enumerate() {
        at[b.index()] = i;
    }
    // Only what the entry reaches counts as a way in.
    let mut preds = f.preds();
    for p in &mut preds {
        p.retain(|b| at[b.index()] != usize::MAX);
    }
    let dom = Dominators::new(f, &preds);
    order.iter().all(|&b| succs(b).iter().all(|&t| at[t.index()] > at[b.index()] || dom.dominates(t, b))).then_some(order)
}

struct InlineScopeOf {
    callee: String,
    call: DebugLoc,
}

/// The generator's locations in the body it runs in: each a frame of its
/// own above the resume, as a call the inliner replaced shows.
struct Rescope<'a> {
    scopes: Option<&'a InlineScopes>,
    call: InlineScopeOf,
    /// The generator's scopes (0: its own code) as they are here.
    made: HashMap<u32, u32>,
}

impl Rescope<'_> {
    fn of(&mut self, loc: DebugLoc) -> DebugLoc {
        let scope = self.scope(loc.scope);
        DebugLoc { scope, ..loc }
    }

    fn scope(&mut self, k: u32) -> u32 {
        let Some(table) = self.scopes else { return k };
        if let Some(&id) = self.made.get(&k) {
            return id;
        }
        let inner = match k {
            0 => common::InlineScope { callee: self.call.callee.clone(), call: self.call.call, at_call: false },
            _ => match table.get(k) {
                Some(s) => common::InlineScope { call: self.of(s.call), ..s },
                None => return k,
            },
        };
        let id = table.intern(inner);
        self.made.insert(k, id);
        id
    }
}

/// A φ to put ahead of a block: its value and the word of each way in.
type NewPhi = (ValueId, Vec<(BlockId, ValueId)>);

/// Uses by name to uses of the definition that reaches them, with φs where
/// several do. A name no definition reaches on some way in is a zero there:
/// a value the generator has not made yet.
struct Ssa {
    names: HashMap<ValueId, ValueId>,
    /// The definition of a name a block ends with.
    last: HashMap<(BlockId, ValueId), ValueId>,
    preds: Vec<Vec<BlockId>>,
    starts: HashMap<(BlockId, ValueId), ValueId>,
    phis: HashMap<BlockId, Vec<NewPhi>>,
    zeros: HashMap<ValueId, ValueId>,
    entry: Vec<MirInst>,
    /// No name needed a zero its type has not.
    whole: bool,
}

impl Ssa {
    fn new(f: &MirFunc, names: HashMap<ValueId, ValueId>) -> Self {
        let mut s = Self {
            names,
            last: HashMap::default(),
            preds: f.preds(),
            starts: HashMap::default(),
            phis: HashMap::default(),
            zeros: HashMap::default(),
            entry: Vec::new(),
            whole: true,
        };
        for p in &mut s.preds {
            p.sort();
            p.dedup();
        }
        for &p in &f.params {
            if s.names.contains_key(&s.name(p)) {
                s.last.insert((f.entry, p), p);
            }
        }
        for b in &f.blocks {
            for d in b.insts.iter().flat_map(MirInst::dests) {
                let n = s.name(d);
                s.last.insert((b.id, n), d);
            }
        }
        s
    }

    fn name(&self, v: ValueId) -> ValueId {
        self.names.get(&v).copied().unwrap_or(v)
    }

    fn at_end(&mut self, f: &mut MirFunc, b: BlockId, n: ValueId) -> ValueId {
        match self.last.get(&(b, n)) {
            Some(&d) => d,
            None => self.at_start(f, b, n),
        }
    }

    fn at_start(&mut self, f: &mut MirFunc, b: BlockId, n: ValueId) -> ValueId {
        if let Some(&v) = self.starts.get(&(b, n)) {
            return v;
        }
        // Up the blocks with one way in.
        let mut run = vec![b];
        let v = loop {
            let b = *run.last().expect("a block");
            match self.preds[b.index()].as_slice() {
                [] => break self.zero(f, n),
                &[p] => {
                    if let Some(&v) = self.last.get(&(p, n)).or(self.starts.get(&(p, n))) {
                        break v;
                    }
                    run.push(p);
                }
                preds => {
                    let preds = preds.to_vec();
                    let ty = f.ty(n);
                    let d = fresh(f, ty);
                    note(f, None, n, d);
                    if let Some(&l) = f.value_locs.get(&n) {
                        f.value_locs.insert(d, l);
                    }
                    self.starts.insert((b, n), d);
                    let args = preds.into_iter().map(|p| (p, self.at_end(f, p, n))).collect();
                    self.phis.entry(b).or_default().push((d, args));
                    break d;
                }
            }
        };
        for b in run {
            self.starts.insert((b, n), v);
        }
        v
    }

    fn zero(&mut self, f: &mut MirFunc, n: ValueId) -> ValueId {
        if let Some(&v) = self.zeros.get(&n) {
            return v;
        }
        let ty = f.ty(n);
        let v = fresh(f, ty);
        note(f, None, n, v);
        self.whole &= define_zero(f, v, &mut self.entry).is_some();
        self.zeros.insert(n, v);
        v
    }

    /// Whether every name has a word wherever it is read.
    fn run(mut self, f: &mut MirFunc) -> bool {
        let mut copies: HashMap<ValueId, ValueId> = HashMap::default();
        for b in 0..f.blocks.len() {
            let id = BlockId(b as u32);
            let mut insts = std::mem::take(&mut f.blocks[b].insts);
            let mut term = f.blocks[b].term.take();
            let mut now: HashMap<ValueId, ValueId> = HashMap::default();
            if id == f.entry {
                now.extend(f.params.iter().map(|&p| (p, p)));
            }
            for inst in &mut insts {
                match inst {
                    MirInst::Phi { args, .. } => {
                        for (from, v) in args.iter_mut() {
                            *v = self.reach(f, *from, *v, None);
                        }
                    }
                    MirInst::Cast { dest, kind: MirCastKind::Word, to, src } if *to == ty_of(f, *src) => {
                        let v = self.reach(f, id, *src, Some(&now));
                        copies.insert(*dest, v);
                    }
                    _ => {
                        let mut to = HashMap::default();
                        for v in inst.operands() {
                            to.insert(v, self.reach(f, id, v, Some(&now)));
                        }
                        inst.rewrite_values(|v| to.get(&v).copied().unwrap_or(v));
                    }
                }
                for d in inst.dests() {
                    now.insert(self.name(d), d);
                }
            }
            if let Some(t) = &mut term {
                let mut to = HashMap::default();
                for v in t.uses().chain(t.binds().iter().copied()) {
                    to.insert(v, self.reach(f, id, v, Some(&now)));
                }
                t.rewrite_values(|v| to.get(&v).copied().unwrap_or(v));
            }
            insts.retain(|i| !copies.contains_key(&i.dest()));
            f.blocks[b].insts = insts;
            f.blocks[b].term = term;
        }
        // Names past the last use of what they stood for.
        f.debug_slots.retain(|_, v| !self.names.contains_key(v));
        let gone = |v: &ValueId| self.names.contains_key(v);
        f.local_binds.retain(|(_, v)| !gone(v));
        let simple = self.simplify(copies);
        for (b, phis) in std::mem::take(&mut self.phis) {
            let made: Vec<MirInst> = phis.into_iter().filter(|(d, _)| !simple.contains_key(d)).map(|(dest, args)| MirInst::Phi { dest, ty: f.ty(dest), args }).collect();
            let insts = &mut f.block_mut(b).insts;
            let old = std::mem::take(insts);
            insts.extend(made);
            insts.extend(old);
        }
        let entry = f.entry;
        let insts = &mut f.block_mut(entry).insts;
        let old = std::mem::take(insts);
        insts.append(&mut self.entry);
        insts.extend(old);
        f.replace_uses(&simple);
        self.whole
    }

    /// The definition a use of `v` in `b` reads: behind the ops that made
    /// `now`, or (`None`) at the block's end.
    fn reach(&mut self, f: &mut MirFunc, b: BlockId, v: ValueId, now: Option<&HashMap<ValueId, ValueId>>) -> ValueId {
        if !self.names.contains_key(&v) {
            return v;
        }
        let n = self.name(v);
        // An argument that is defined once keeps its name.
        if n != v && !self.names.contains_key(&n) {
            return n;
        }
        match now {
            Some(now) => now.get(&n).copied().unwrap_or_else(|| self.at_start(f, b, n)),
            None => self.at_end(f, b, n),
        }
    }

    /// The copies, and the φs that merge one value with themselves, each
    /// with the value it is.
    fn simplify(&self, mut same: HashMap<ValueId, ValueId>) -> HashMap<ValueId, ValueId> {
        loop {
            let before = same.len();
            for (d, args) in self.phis.values().flatten() {
                if same.contains_key(d) {
                    continue;
                }
                let mut one = None;
                let only = args.iter().all(|(_, a)| {
                    let a = super::func::resolve(&same, *a);
                    a == *d || *one.get_or_insert(a) == a
                });
                if let (true, Some(v)) = (only, one) {
                    same.insert(*d, v);
                }
            }
            if same.len() == before {
                return same;
            }
        }
    }
}

//! Generators as state machines (#3740).
//!
//! A generator's body needs no stack of its own: only its own frame can be
//! suspended, always at a `yield`, so what it needs afterwards is the
//! values that live past that `yield`. Its record
//! ([`common::rt_layout::gen_record`]) holds them, and the body is an ordinary function on the resumer's stack
//! that takes the record's words:
//!
//! - its entry reads which `yield` the record waits at and goes on after it
//!   (0: from the start), leaving 0 there, so a body that returns or
//!   unwinds is done with nothing more to say;
//! - a `yield` stores its live values and its own number and returns the
//!   yielded word.
//!
//! The unwind homes (what a panic releases, and what the cycle collector
//! reads of a suspended frame) live in the record for good, so a `yield`
//! moves none. A parameter does not change (MIR is SSA), so it stays in the
//! word the record came with.
//!
//! What keeps a stack of its own: a body a debugger stops in, whose frame
//! it reads there, and one whose frame would not fit [`MAX_WORDS`].

use compiler::native_mir::{MirFunc, MirInst, ValueId};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

/// The entry table counts a frame in units of this many words, past
/// [`ENTRY_STACK`].
const UNIT: usize = 4;

/// What [`common::rt_layout::entry::GENERATOR`] holds of a generator that
/// runs on a stack of its own; above it, one that does not, and its frame.
const ENTRY_STACK: usize = 1;

/// The most words such a frame has.
const MAX_WORDS: usize = (u8::MAX as usize - ENTRY_STACK - 1) * UNIT;

/// The frame of a generator compiled as a state machine: its record's
/// words are its parameters, its homes, then a word for each value some
/// `yield` keeps.
pub struct Frame {
    /// Words of the frame past the parameters.
    words: usize,
    /// Where the homes start, in bytes from the parameters.
    pub homes: i32,
    /// Where each value kept lives, parameters among them.
    pub at: HashMap<ValueId, i32>,
    /// The constants among them, made again after a `yield`.
    pub consts: HashMap<ValueId, MirInst>,
    /// What lives after each `yield` (by its dest), in value order.
    pub live: HashMap<ValueId, Vec<ValueId>>,
}

impl Frame {
    /// The frame of generator `f`, or `None` when it keeps a stack.
    pub fn of(f: &MirFunc) -> Option<Self> {
        if f.debug_keep || f.ret_hi_ty.is_some() {
            return None;
        }
        let live = live_after_yields(f);
        let params = f.params.len();
        let mut at: HashMap<ValueId, i32> = f.params.iter().enumerate().map(|(i, &p)| (p, i as i32 * 8)).collect();
        let mut next = params + f.homes.len();
        let insts = f.blocks.iter().flat_map(|b| &b.insts);
        let consts: HashMap<ValueId, MirInst> = insts.filter(|i| matches!(i, MirInst::Const { .. })).map(|i| (i.dest(), i.clone())).collect();
        let mut kept: Vec<ValueId> = live.values().flatten().copied().filter(|v| !consts.contains_key(v)).collect();
        kept.sort_unstable();
        for v in kept {
            at.entry(v).or_insert_with(|| {
                next += 1;
                (next as i32 - 1) * 8
            });
        }
        let words = next - params;
        (words <= MAX_WORDS).then_some(Self { words, homes: params as i32 * 8, at, consts, live })
    }

    /// What the entry table says of its body.
    pub fn entry_byte(frame: Option<&Self>) -> u8 {
        frame.map_or(ENTRY_STACK, |f| ENTRY_STACK + 1 + f.words.div_ceil(UNIT)) as u8
    }
}

/// The values that live past each `yield` of `f` other than its own, by the
/// yield's dest. A delegate's handle lives while its `yield from` waits.
fn live_after_yields(f: &MirFunc) -> HashMap<ValueId, Vec<ValueId>> {
    let index: HashMap<_, usize> = f.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    // The owners a wait checks its homes against are read at its call.
    let owners = |inst: &MirInst| {
        let proof = f.wait_owners.as_deref().filter(|p| p.site == inst.dest());
        proof.into_iter().flat_map(|p| p.slots.iter().map(|&(v, _)| v))
    };
    let mut live_in: Vec<HashSet<ValueId>> = vec![HashSet::default(); f.blocks.len()];
    let mut out: HashMap<ValueId, Vec<ValueId>> = HashMap::default();
    let mut walk = |b: usize, live_in: &[HashSet<ValueId>], last: bool| {
        let block = &f.blocks[b];
        let mut live: HashSet<ValueId> = HashSet::default();
        if let Some(term) = &block.term {
            for to in term.successors() {
                let to = index[&to];
                live.extend(live_in[to].iter().copied());
                for inst in &f.blocks[to].insts {
                    if let MirInst::Phi { args, .. } = inst {
                        live.extend(args.iter().filter(|(p, _)| *p == block.id).map(|&(_, v)| v));
                    }
                }
            }
            live.extend(term.uses());
        }
        for inst in block.insts.iter().rev() {
            for d in inst.dests() {
                live.remove(&d);
            }
            if let MirInst::Yield { dest, value, from, .. } = inst {
                if *from {
                    live.insert(*value);
                }
                if last {
                    let mut keep: Vec<ValueId> = live.iter().copied().collect();
                    keep.sort_unstable();
                    out.insert(*dest, keep);
                }
            }
            if !matches!(inst, MirInst::Phi { .. }) {
                live.extend(inst.operands());
                live.extend(owners(inst));
            }
        }
        live
    };
    loop {
        let mut changed = false;
        for b in (0..f.blocks.len()).rev() {
            let live = walk(b, &live_in, false);
            if live.len() != live_in[b].len() {
                live_in[b] = live;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for b in 0..f.blocks.len() {
        walk(b, &live_in, true);
    }
    out
}

//! Wide direct calls: a small object of words (a tuple, an instance of a
//! class copied by value, an `Option` of a
//! tuple, which is a niche word over the tuple object, a `Result` of a
//! tuple whose `Err` is a heap word, also a niche word, an enum object of
//! any variants such as a `Result` of a tuple whose `Err` is a number or a
//! `Result<Option<int>, E>`, or any nesting of those) crosses a direct call as its words when neither side
//! needs the object, up to sixteen words once flattened (past the
//! registers, on the stack).
//!
//! A body gets a twin, `name$words`, that takes such a parameter as its
//! words (one MIR parameter per word) and returns such a result as its
//! words (`Return { lo, hi, more }`), and each direct call that can hand
//! over and take the words calls the twin instead. So neither side builds
//! the object: not the caller's argument, not the callee's result.
//!
//! A value's words are its *leaves*, by one rule at any depth: an item of
//! a tuple is a leaf word (a number, a heap word) or, when it is itself a
//! tuple the pass takes apart, that tuple's words in place; an `Option`
//! of a tuple adds a `bool` word, `true` for `Some`, after its tuple's; a
//! `Result` too (`true` for `Ok`), and its `Err` payload shares one of the
//! `Ok` tuple's leaf words (`Lay::res`). An enum object's words are its
//! variants' payload words, overlaid from the first word where every
//! variant's types agree (a word one variant leaves unused holds zero
//! there), and a tag word last (`Lay::variants`); a `jumpifmatch` on it
//! compares the tag word, and a payload read takes its variant's words.
//! So `((int, int), int)`, `(string, int, int)` and
//! `Option<((int, int), string)>` are three, three and four words. The
//! only bound is the word budget (`MAX_WORDS`); a tuple whose nested words do not
//! fit keeps its inner tuples as heap words.
//!
//! What "can" means is one question per value of a body (a *node*: a
//! value with its `Word` casts, safepoint barriers and copy-on-write
//! shares): whether its words are known where it is made (a fresh
//! `alloc.tuple`, a `None`, a twin's parameter, a switched call's result,
//! a φ of such, an item load of a node whose words are known) and every
//! read of it takes words (an item load, a `Some` test, an item of a
//! tuple taken apart, an argument the twin takes as words, the twin's
//! return, an early free). The answers depend on each other across calls,
//! so they are a greatest fixpoint over the whole program: start from
//! "every node dissolves", drop what breaks, repeat.
//!
//! An instance of a value class ([`MirFunc::value_objects`]) may be
//! written: each write makes a new node for the same object, φs join them
//! ([`Versions`]), and the words a twin wrote of a parameter come back
//! after its result, for the caller to go on with ([`Program::outs`]).
//!
//! The body itself stays for every other caller (function values,
//! dictionaries, the runtime's entries, calls that cannot pass words).
//! Runs on the captured bodies before counts are inserted
//! ([`super::native_capture`]), so the object's counts never appear: a
//! heap word among the words is counted as any other word of its type (a
//! parameter borrowed, a call's result owned).

use std::collections::BTreeMap;
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::rc::Rc;

use super::cse::dce;
use super::func::{MirFunc, ValueClass};
use super::inst::{BlockId, MirAllocKind, MirBinOp, MirCastKind, MirCmpOp, MirConst, MirGcKind, MirInst, MirUnaryOp, Terminator, ValueId, MAX_CALL_RET_MORE};
use super::native_capture::NativeBody;
use super::ty::MirTy;
use crate::bodies::Label;

/// What a call gives back of the objects it wrote: each word of an out
/// parameter, by parameter and slot.
type OutWords = Vec<((usize, usize), ValueId)>;

/// The most words a value crosses a call in: past the registers, the
/// arguments spill to the stack and the results come back in a return
/// area the caller gives.
const MAX_WORDS: usize = 2 + MAX_CALL_RET_MORE;

fn new_value(f: &mut MirFunc, ty: MirTy) -> ValueId {
    let v = ValueId(f.types.len() as u32);
    f.types.push(ty);
    v
}

/// A zero word of type `ty`, made in `out`: no object, in a heap word.
fn zero(f: &mut MirFunc, ty: MirTy, out: &mut Vec<MirInst>) -> ValueId {
    let c = match ty {
        MirTy::F64 => MirConst::F64(0),
        MirTy::Bool => MirConst::Bool(false),
        _ => MirConst::I64(0),
    };
    let z = new_value(f, c.ty());
    out.push(MirInst::Const { dest: z, c });
    as_word(f, z, ty, out)
}

/// `v` through `Word` casts to the value they reinterpret.
fn through_casts(f: &MirFunc, mut v: ValueId) -> ValueId {
    while let Some(MirInst::Cast { kind: MirCastKind::Word, src, .. }) = f.def_inst(v) {
        v = *src;
    }
    v
}

/// The word type two items in one place agree on: `int` words join (one
/// that may hold an object is counted), others must be the same.
fn join_word(a: MirTy, b: MirTy) -> Option<MirTy> {
    if a.is_int() && b.is_int() {
        Some(if a == MirTy::I64 && b == MirTy::I64 { MirTy::I64 } else { MirTy::MaybeObj })
    } else {
        (a == b).then_some(a)
    }
}

/// The word two values that share a place in a sum's words (an `Ok`'s
/// and an `Err`'s, `Lay::err`) are carried in: their own type when they
/// agree, an `int` word for a `float` or `bool` beside an `int` (the same
/// bits, as a pair's payload), a maybe-object word for a heap word beside
/// a number or another kind of heap word.
fn union_word(a: MirTy, b: MirTy) -> Option<MirTy> {
    if let Some(j) = join_word(a, b) {
        return Some(j);
    }
    let num = |t: MirTy| matches!(t, MirTy::I64 | MirTy::F64 | MirTy::Bool);
    match (a, b) {
        (a, b) if num(a) && num(b) && (a == MirTy::I64 || b == MirTy::I64) => Some(MirTy::I64),
        (a, b) if (a.is_heap_word() || a.is_int()) && (b.is_heap_word() || b.is_int()) => Some(MirTy::MaybeObj),
        _ => None,
    }
}

/// Whether a value of type `t` goes in (or comes out of) a word of type
/// `word`: as it is, or by a `Word` cast (a heap word in a maybe-object
/// word a `Result` shares, `Lay::res`).
fn fits(word: MirTy, t: MirTy) -> bool {
    join_word(word, t).is_some() || union_word(word, t) == Some(word)
}

/// `v` as a value of type `to`, by a `Word` cast pushed to `out` when its
/// type differs (an `int` word and a maybe-object word are one).
fn as_word(f: &mut MirFunc, v: ValueId, to: MirTy, out: &mut Vec<MirInst>) -> ValueId {
    let from = f.ty(v);
    if from.word_class() == to.word_class() {
        return v;
    }
    let d = new_value(f, to);
    out.push(MirInst::Cast { dest: d, kind: MirCastKind::Word, to, src: v });
    d
}

/// Copy-on-write share or unique of heap word `v`, a niche word included:
/// the word after it, of the same type.
fn cow_word(f: &mut MirFunc, v: ValueId, unique: bool, out: &mut Vec<MirInst>) -> ValueId {
    let ty = f.ty(v);
    let src = as_word(f, v, MirTy::HeapRef, out);
    let copy = new_value(f, MirTy::HeapRef);
    out.push(MirInst::Cow { dest: copy, src, unique, field: None });
    let dest = new_value(f, MirTy::HeapRef);
    out.push(MirInst::GcBarrier { dest, kind: MirGcKind::Safepoint, object: copy });
    as_word(f, dest, ty, out)
}

/// An item's word type by its kind: an `int` item the tuple's kinds do
/// not call a scalar may hold an object.
fn item_ty(t: MirTy, kind: u8) -> MirTy {
    match t {
        t if t.is_int() && kind == common::WORD_SCALAR => MirTy::I64,
        t if t.is_int() => MirTy::MaybeObj,
        t => t,
    }
}

/// Where a node's object comes from.
#[derive(Clone, Debug)]
enum Src {
    /// A fresh tuple of words, or a class instance once each field had its
    /// first store: each item and its node. `anchor` is the instruction
    /// (its dest) the words are known at.
    Alloc { items: Vec<(ValueId, Option<usize>)>, kind: MirAllocKind, kinds: common::PackedKinds, anchor: ValueId },
    /// Parameter `j` of the body.
    Param(usize),
    /// The result of call `c` (an index into [`Body::calls`]).
    Call(usize),
    /// A φ of other nodes' objects: its incoming nodes, by block.
    Phi(Vec<(BlockId, usize)>),
    /// Node `parent`'s object once the field store `dest` put `value` (node
    /// `inner`) in its field `slot`.
    Set { parent: usize, slot: usize, value: ValueId, inner: Option<usize>, dest: ValueId },
    /// Node `parent`'s object once `dest`, a copy-on-write unique of its
    /// field `slot` in place, ran.
    Renew { parent: usize, slot: usize, dest: ValueId },
    /// Node `parent`'s object once call `call` wrote it, its argument `j`.
    Out { parent: usize, call: usize, j: usize },
    /// The copy-on-write unique `dest` of node `parent`'s object. `share`:
    /// the source may still be read, so what its words name has one more
    /// name and is marked shared.
    Copy { parent: usize, dest: ValueId, share: bool },
    /// An object from somewhere else: never words, its shape unknown.
    Unknown,
    /// Item `slot` of node `parent`, an object word.
    Item { parent: usize, slot: usize },
    /// `None`: the niche word `0`.
    None,
    /// `Err(payload)`: a `Result` niche word, the payload's address with
    /// bit 0 set.
    Err { payload: ValueId },
    /// The `Err` payload of node `parent` (its niche word with bit 0
    /// cleared), an object word.
    ErrOf { parent: usize },
    /// Payload `slot` of node `parent`, an enum object, an object word
    /// itself (a `matchpayload`), read as variant `tag`.
    VItem { parent: usize, tag: VTag, slot: usize },
    /// Anything else (another kind of tuple, a tuple of boxed values).
    Opaque,
}

impl Src {
    /// An item node's parent and slot.
    fn item(&self) -> Option<(usize, usize)> {
        match *self {
            Src::Item { parent, slot } => Some((parent, slot)),
            _ => None,
        }
    }
}

/// The variant a `matchpayload` reads: the one a `jumpifmatch` it feeds
/// or that leads to its block tests (`Is`), or the one left once the
/// `jumpifmatch`es that lead to its block ruled the others out (`Not`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum VTag {
    Is(u32),
    Not(Vec<u32>),
}

impl VTag {
    /// The variant among `tags` (an enum's, sorted) it names, if one.
    fn among(&self, tags: &[u32]) -> Option<u32> {
        match self {
            VTag::Is(t) => tags.contains(t).then_some(*t),
            VTag::Not(out) => {
                let mut left = tags.iter().filter(|t| !out.contains(t));
                let t = *left.next()?;
                left.next().is_none().then_some(t)
            }
        }
    }
}

/// A read of a node's object.
#[derive(Clone, Debug)]
enum Use {
    /// `productload` of item `slot` into `dest`.
    Load { dest: ValueId, slot: usize },
    /// `lnot`: whether an `Option` is `None`.
    Test,
    /// Argument `j` of call `c`.
    Arg { call: usize, j: usize },
    /// The body's `return`.
    Ret,
    /// An incoming value of the φ of node `n`.
    Phi(usize),
    /// The object goes on as node `n`: a write, or a copy-on-write copy.
    Next(usize),
    /// The words a written parameter leaves its caller, at a `return`.
    Give,
    /// Item `slot` of node `parent`'s fresh tuple, or stored in its field.
    Within { parent: usize, slot: usize },
    /// An early free, a frame word's clear or a `keepalive` (its unit
    /// token `dest`): nothing to free once there is no object. An early
    /// free or a `keepalive` still holds the words that may be objects to
    /// its place (`keep`), as the object held them: a `drop` they owe runs
    /// no earlier.
    Drop { dest: ValueId, keep: bool },
    /// `iand` of a `Result`'s niche word with `1` into `dest`: whether it
    /// is an `Err`.
    ErrBit { dest: ValueId },
    /// `ixor` of a `Result`'s niche word with `1` into `dest`: its `Err`
    /// payload.
    ErrPayload { dest: ValueId },
    /// The payload of node `parent`, an `Err`.
    ErrIn { parent: usize },
    /// `matchpayload` of payload `slot` of an enum object into `dest`,
    /// read as variant `tag`.
    VLoad { dest: ValueId, tag: VTag, slot: usize },
    /// Payload `slot` of node `parent`'s fresh enum of variant `tag`.
    VWithin { parent: usize, tag: u32, slot: usize },
    /// The `jumpifmatch` of block `block` on variant `tag`.
    Match { block: usize, tag: u32 },
}

#[derive(Clone, Debug)]
struct Node {
    /// The value its casts and barriers start from, then those.
    members: Vec<ValueId>,
    src: Src,
    uses: Vec<Use>,
    /// Some read is none of [`Use`].
    other: bool,
    /// Some member is an `Option`'s niche word.
    niche: bool,
    /// Some member is a `Result`'s niche word.
    res: bool,
}

#[derive(Clone, Debug)]
struct CallSite {
    dest: ValueId,
    /// The callee's body, when it is one of the captured bodies.
    callee: Option<usize>,
    args: Vec<ValueId>,
    /// Each argument's node, as the call takes it.
    nodes: Vec<Option<usize>>,
    /// The call reads its callee's one-word result (no `dest_hi`).
    one_word: bool,
    /// How many words of a result it reads, and its block.
    words: usize,
    block: usize,
    /// A planned tail call: its block returns what it gives.
    tail: bool,
}

/// How a `return` of a body leaves.
#[derive(Clone, Copy, Debug)]
enum RetSite {
    /// Node `n`'s object.
    Node(usize),
    /// `None`: the niche word `0`.
    None,
    /// Anything else.
    Other,
}

/// One captured body, as the fixpoint reads it.
struct Body {
    nodes: Vec<Node>,
    member: HashMap<ValueId, usize>,
    calls: Vec<CallSite>,
    rets: Vec<(usize, RetSite)>,
    params: Vec<Option<usize>>,
    /// Each parameter's fields the body writes, a bit each: its caller sees
    /// the writes, so the twin returns those words ([`param_writes`]).
    writes: Vec<Writes>,
    /// Per `return`, the node of each written parameter there, by parameter.
    gives: Vec<(usize, Vec<(usize, usize)>)>,
    /// `φ`s the pass adds for objects written on one way into a block.
    phis: Vec<(usize, usize)>,
    /// The node a call leaves a written argument as, by call and argument.
    outs: HashMap<(usize, usize), usize>,
    /// Test instructions (`lnot`) by dest: the node read.
    tests: HashMap<ValueId, usize>,
    /// Class instances' first field stores, gone with the object.
    inits: HashMap<usize, Vec<ValueId>>,
    /// The body may have a twin.
    twinnable: bool,
    /// Its one-word result is a heap word an object of words can stand for.
    wide_ret: bool,
    /// Per node: it, or a node a φ joins or a tuple nests it with, meets a
    /// call edge (a parameter, a call's result or argument, a return) or a
    /// φ (a value a branch picks or a loop carries). Others are
    /// `forward_tuple_loads`' to take apart, not this pass's.
    wanted: Vec<bool>,
}

fn twinnable(name: &str, f: &MirFunc) -> bool {
    !(f.cleanup.is_some()
        || super::frame_words::is_generator(f)
        || f.debug_keep
        || f.keep_lines
        || f.opaque_words
        || f.emit_refusal.is_some()
        || name.ends_with("::drop"))
}

/// How many words a body returns.
fn ret_words(f: &MirFunc) -> usize {
    usize::from(f.ret_ty.is_some()) + usize::from(f.ret_hi_ty.is_some()) + f.ret_more_tys.len()
}

fn object_word(t: MirTy) -> bool {
    matches!(t, MirTy::HeapRef | MirTy::NicheOpt | MirTy::NicheRes)
}

/// The variant `matchpayload` `dest` of node `node`'s enum reads
/// ([`VTag`]): the `jumpifmatch` of its block it feeds, else the ones on
/// the one way into its block.
fn vtag(f: &MirFunc, preds: &[Vec<usize>], block_of: &HashMap<ValueId, usize>, member: &HashMap<ValueId, usize>, dest: ValueId, node: usize) -> VTag {
    let on_node = |v: &ValueId| member.get(v) == Some(&node);
    let Some(&mut_b) = block_of.get(&dest) else { return VTag::Not(Vec::new()) };
    if let Some(Terminator::JumpIfMatch { scrutinee, tag, payloads, .. }) = &f.blocks[mut_b].term
        && on_node(scrutinee)
        && payloads.contains(&dest)
    {
        return VTag::Is(*tag);
    }
    let mut out = Vec::new();
    let mut cur = mut_b;
    for _ in 0..f.blocks.len() {
        let [p] = preds[cur][..] else { break };
        match &f.blocks[p].term {
            Some(Terminator::JumpIfMatch { scrutinee, tag, taken, not_taken, .. }) if on_node(scrutinee) && taken != not_taken => {
                if taken.index() == cur {
                    return VTag::Is(*tag);
                }
                out.push(*tag);
            }
            _ => break,
        }
        cur = p;
    }
    VTag::Not(out)
}

/// The most fields a class instance taken apart has: a bit each in
/// [`param_writes`].
const MAX_FIELDS: usize = MAX_WORDS;

/// The fields of an object something writes, a bit each
/// ([`ValueClass::bit`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Writes {
    /// Written at all: a store, or a copy-on-write unique in place.
    any: u32,
    /// Stored to: what the field held is let go.
    stored: u32,
}

impl std::ops::BitOr for Writes {
    type Output = Writes;
    fn bitor(self, o: Writes) -> Writes {
        Writes { any: self.any | o.any, stored: self.stored | o.stored }
    }
}

/// Per body and parameter, the fields a call writes through it: in the
/// body, or in a callee it hands the object to. The caller's place sees
/// those writes (an `inout` argument, `docs/internals/cow-calls.md`).
fn param_writes(bodies: &[NativeBody], by_label: &HashMap<Label, usize>) -> Vec<Vec<Writes>> {
    let mut writes: Vec<Vec<Writes>> = bodies.iter().map(|b| vec![Writes::default(); b.mir.params.len()]).collect();
    // `(callee, parameter)` handed `(body, parameter)`.
    let mut handed: HashMap<(usize, usize), Vec<(usize, usize)>> = HashMap::default();
    let mut work = Vec::new();
    for (bi, b) in bodies.iter().enumerate() {
        let f = &b.mir;
        for (j, &p) in f.params.iter().enumerate() {
            if !object_word(f.ty(p)) {
                continue;
            }
            let mut names: HashSet<ValueId> = HashSet::from_iter([p]);
            loop {
                let before = names.len();
                for i in f.blocks.iter().flat_map(|b| &b.insts) {
                    let (dest, on) = match i {
                        MirInst::Cast { kind: MirCastKind::Word, dest, src, .. } => (*dest, names.contains(src)),
                        MirInst::GcBarrier { dest, object, .. } => (*dest, names.contains(object)),
                        MirInst::Cow { dest, src, unique: false, .. } | MirInst::Cow { dest, src, field: Some(_), .. } => (*dest, names.contains(src)),
                        MirInst::Phi { dest, args, .. } => (*dest, args.iter().any(|(_, a)| names.contains(a))),
                        _ => continue,
                    };
                    if on {
                        names.insert(dest);
                    }
                }
                if names.len() == before {
                    break;
                }
            }
            for i in f.blocks.iter().flat_map(|b| &b.insts) {
                match i {
                    MirInst::HeapFieldStore { object, index, .. } if names.contains(object) => {
                        let bit = ValueClass::bit(*index as usize);
                        writes[bi][j] = writes[bi][j] | Writes { any: bit, stored: bit };
                    }
                    MirInst::Cow { src, field: Some(index), .. } if names.contains(src) => writes[bi][j].any |= ValueClass::bit(*index as usize),
                    MirInst::Call { target, args, .. } => {
                        for (k, _) in args.iter().enumerate().filter(|(_, a)| names.contains(a)) {
                            if let Some(&t) = by_label.get(target) {
                                handed.entry((t, k)).or_default().push((bi, j));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if writes[bi][j].any != 0 {
                work.push((bi, j));
            }
        }
    }
    while let Some((t, k)) = work.pop() {
        let mask = writes[t][k];
        for &(b, j) in handed.get(&(t, k)).into_iter().flatten() {
            if writes[b][j] | mask != writes[b][j] {
                writes[b][j] = writes[b][j] | mask;
                work.push((b, j));
            }
        }
    }
    writes
}

/// Per body, whether the object it returns may be one an argument names:
/// the caller has another name for it then. An object the body makes, or
/// one a call that makes its own gives it, is nobody else's.
fn hands_back(bodies: &[NativeBody], by_label: &HashMap<Label, usize>) -> Vec<bool> {
    let mut back = vec![false; bodies.len()];
    // The callers whose result is a callee's.
    let mut passed_on: HashMap<usize, Vec<usize>> = HashMap::default();
    for (bi, b) in bodies.iter().enumerate() {
        let f = &b.mir;
        let defs = f.defs();
        let mut work: Vec<ValueId> = f.blocks.iter().filter_map(|b| if let Some(Terminator::Return { lo, .. }) = &b.term { *lo } else { None }).collect();
        let mut seen: HashSet<ValueId> = work.iter().copied().collect();
        while let Some(v) = work.pop() {
            let from = match defs.get(&v).map(|(_, i)| *i) {
                Some(MirInst::Alloc { .. } | MirInst::Const { .. }) => continue,
                Some(MirInst::Cast { src, .. } | MirInst::Cow { src, .. }) => vec![*src],
                Some(MirInst::GcBarrier { object, .. }) => vec![*object],
                Some(MirInst::Bin { lhs, rhs, .. }) => vec![*lhs, *rhs],
                Some(MirInst::Phi { args, .. }) => args.iter().map(|&(_, a)| a).collect(),
                Some(MirInst::Call { target, .. }) if by_label.contains_key(target) => {
                    passed_on.entry(by_label[target]).or_default().push(bi);
                    continue;
                }
                _ => {
                    back[bi] = true;
                    break;
                }
            };
            work.extend(from.into_iter().filter(|a| seen.insert(*a)));
        }
    }
    let mut work: Vec<usize> = (0..bodies.len()).filter(|&b| back[b]).collect();
    while let Some(t) = work.pop() {
        for &b in passed_on.get(&t).into_iter().flatten() {
            if !std::mem::replace(&mut back[b], true) {
                work.push(b);
            }
        }
    }
    back
}

/// The first stores of a fresh class instance: one in each field, in the
/// allocation's block, before anything else reads the object.
struct Init {
    /// The words stored, by field.
    values: Vec<ValueId>,
    /// The stores' dests, in order.
    dests: Vec<ValueId>,
    /// The last store's index in its block.
    last: usize,
}

/// [`Init`] of the allocation at `at` of block `b`, when the pass can take
/// the object's fields for its words: each is a number by its kind or a
/// heap word.
fn first_stores(f: &MirFunc, b: usize, at: usize, used: &HashSet<ValueId>) -> Option<Init> {
    let insts = &f.blocks[b].insts;
    let MirInst::Alloc { dest, kind: MirAllocKind::Object { nfields, .. }, elems, kinds } = &insts[at] else { return None };
    let n = *nfields as usize;
    if !(1..=MAX_FIELDS).contains(&n) || !elems.is_empty() {
        return None;
    }
    let mut names = vec![*dest];
    let mut values = vec![None; n];
    let mut dests = Vec::with_capacity(n);
    for (ii, i) in insts.iter().enumerate().skip(at + 1) {
        match i {
            MirInst::GcBarrier { dest, object, .. } if names.contains(object) => names.push(*dest),
            MirInst::HeapFieldStore { dest, object, value, index, owned: None, .. } if names.contains(object) && !names.contains(value) => {
                let ty = f.ty(*value);
                let known = ty.is_heap_word() || matches!(ty, MirTy::F64 | MirTy::Bool) || ty == MirTy::I64 && common::packed_word_kind(*kinds, *index as usize) == common::WORD_SCALAR;
                let slot = values.get_mut(*index as usize)?;
                if slot.is_some() || !known || used.contains(dest) {
                    return None;
                }
                *slot = Some(*value);
                dests.push(*dest);
                if dests.len() == n {
                    return Some(Init { values: values.into_iter().collect::<Option<_>>()?, dests, last: ii });
                }
            }
            i if i.operands().iter().any(|o| names.contains(o)) => return None,
            _ => {}
        }
    }
    None
}

/// Which node stands for an object at each place of a body. An object
/// nothing writes after it was made is one node; each write of another
/// gives it a new one, and where two ways into a block bring different
/// ones, a φ joins them.
struct Versions {
    preds: Vec<Vec<BlockId>>,
    /// `(object, block)`: the nodes defined there, each from an index on.
    defs: HashMap<(usize, usize), Vec<(isize, usize)>>,
    /// `(object, block)`: the node at the block's start, once asked for.
    start: HashMap<(usize, usize), usize>,
    /// The φs added: node and block.
    phis: Vec<(usize, usize)>,
}

const END: isize = isize::MAX;

impl Versions {
    /// The node of `object` right before instruction `at` of block `b`.
    fn at(&mut self, nodes: &mut Vec<Node>, object: usize, mut b: usize, mut at: isize) -> usize {
        let mut path = Vec::new();
        let found = loop {
            if let Some(&(_, v)) = self.defs.get(&(object, b)).and_then(|ds| ds.iter().rev().find(|(i, _)| *i < at)) {
                break v;
            }
            if let Some(&v) = self.start.get(&(object, b)) {
                break v;
            }
            match self.preds[b][..] {
                // Unreachable: any node will do.
                [] => break object,
                [p] if path.len() <= self.preds.len() => {
                    path.push(b);
                    (b, at) = (p.index(), END);
                }
                [_] => break object,
                _ => {
                    let n = nodes.len();
                    let (niche, res) = (nodes[object].niche, nodes[object].res);
                    nodes.push(Node { members: Vec::new(), src: Src::Unknown, uses: Vec::new(), other: false, niche, res });
                    self.start.insert((object, b), n);
                    self.phis.push((n, b));
                    let args = self.preds[b].clone().into_iter().map(|p| (p, self.at(nodes, object, p.index(), END))).collect();
                    nodes[n].src = Src::Phi(args);
                    break n;
                }
            }
        };
        for b in path {
            self.start.insert((object, b), found);
        }
        found
    }

    /// Put the one node a φ joins in the φ's place, to a fixed point: what
    /// each node stands for.
    fn simplify(&mut self, nodes: &mut [Node]) -> Vec<usize> {
        let mut is: Vec<usize> = (0..nodes.len()).collect();
        fn find(is: &[usize], mut n: usize) -> usize {
            while is[n] != n {
                n = is[n];
            }
            n
        }
        loop {
            let mut changed = false;
            for &(n, _) in &self.phis {
                if is[n] != n {
                    continue;
                }
                let Src::Phi(args) = &nodes[n].src else { continue };
                let mut one = None;
                let same = args.iter().map(|&(_, a)| find(&is, a)).filter(|&a| a != n).all(|a| *one.get_or_insert(a) == a);
                if let (true, Some(a)) = (same, one) {
                    is[n] = a;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let out: Vec<usize> = (0..nodes.len()).map(|n| find(&is, n)).collect();
        self.phis.retain(|&(n, _)| {
            if out[n] != n {
                nodes[n].src = Src::Unknown;
                return false;
            }
            if let Src::Phi(args) = &mut nodes[n].src {
                for (_, a) in args {
                    *a = out[*a];
                }
            }
            true
        });
        out
    }
}

/// `values`: the classes whose instances are no more than their words
/// (`MirFunc::value_objects`). `writes`: [`param_writes`]; `back`:
/// [`hands_back`].
fn read_body(at: usize, name: &str, f: &MirFunc, by_label: &HashMap<Label, usize>, values: &BTreeMap<u32, ValueClass>, writes: &[Vec<Writes>], back: &[bool]) -> Body {
    let twin = twinnable(name, f);
    let defs = f.defs();
    // `v` is `0` through `Word` casts: a `None`.
    let is_zero = |mut v: ValueId| loop {
        match defs.get(&v).map(|(_, i)| *i) {
            Some(MirInst::Cast { kind: MirCastKind::Word, src, .. }) => v = *src,
            Some(MirInst::Const { c: MirConst::I64(0), .. }) => return true,
            _ => return false,
        }
    };
    let is_one = |v: ValueId| matches!(defs.get(&v).map(|(_, i)| *i), Some(MirInst::Const { c: MirConst::I64(1), .. }));
    // `a op 1` (either way round): `a`.
    let with_one = |lhs: ValueId, rhs: ValueId| {
        if is_one(rhs) {
            Some(lhs)
        } else if is_one(lhs) {
            Some(rhs)
        } else {
            None
        }
    };
    let used: HashSet<ValueId> = f.blocks.iter().flat_map(|b| b.insts.iter().flat_map(|i| i.operands()).chain(b.term.iter().flat_map(|t| t.uses().collect::<Vec<_>>()))).collect();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); f.blocks.len()];
    for (bi, b) in f.blocks.iter().enumerate() {
        for s in b.term.iter().flat_map(|t| t.successors()) {
            preds[s.index()].push(bi);
        }
    }
    let block_of: HashMap<ValueId, usize> = f.blocks.iter().enumerate().flat_map(|(bi, b)| b.insts.iter().map(move |i| (i.dest(), bi))).collect();
    let mut nodes: Vec<Node> = Vec::new();
    let mut member: HashMap<ValueId, usize> = HashMap::default();
    let mut calls: Vec<CallSite> = Vec::new();
    let mut call_of: HashMap<ValueId, usize> = HashMap::default();
    let mut params = vec![None; f.params.len()];
    // Where each node's object starts: a block and an index in it.
    let mut born: Vec<(usize, isize)> = Vec::new();
    // The stores that make a class instance: the store's dest, its node and
    // field; and each such node's.
    let mut init_of: HashMap<ValueId, (usize, usize)> = HashMap::default();
    let mut inits: HashMap<usize, Vec<ValueId>> = HashMap::default();
    let add = |root: ValueId, src: Src, at: (usize, isize), nodes: &mut Vec<Node>, member: &mut HashMap<ValueId, usize>, born: &mut Vec<(usize, isize)>| {
        member.insert(root, nodes.len());
        nodes.push(Node { members: vec![root], src, uses: Vec::new(), other: false, niche: f.ty(root) == MirTy::NicheOpt, res: f.ty(root) == MirTy::NicheRes });
        born.push(at);
    };
    for (j, &p) in f.params.iter().enumerate() {
        if object_word(f.ty(p)) {
            params[j] = Some(nodes.len());
            add(p, Src::Param(j), (f.entry.index(), -1), &mut nodes, &mut member, &mut born);
        }
    }
    // Items by node, once every node is known.
    let words_of = |elems: &[ValueId]| elems.iter().map(|&e| (e, None)).collect::<Vec<_>>();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            let here = (bi, ii as isize);
            match i {
                MirInst::Alloc { dest, kind, elems, kinds } if *kind == MirAllocKind::TUPLE => {
                    let words = elems.len() < common::PACKED_KIND_WORDS && elems.iter().all(|e| f.ty(*e).is_word_lane());
                    let src = if words { Src::Alloc { items: words_of(elems), kind: *kind, kinds: *kinds, anchor: *dest } } else { Src::Opaque };
                    add(*dest, src, here, &mut nodes, &mut member, &mut born);
                }
                // A variant of an enum object: its payload words, an object
                // one nesting as a tuple's item does.
                MirInst::Alloc { dest, kind: kind @ MirAllocKind::Enum { .. }, elems, kinds } if *kind != MirAllocKind::TUPLE => {
                    let words = elems.len() < common::PACKED_KIND_WORDS && elems.iter().all(|e| f.ty(*e).is_word_lane());
                    if words {
                        add(*dest, Src::Alloc { items: words_of(elems), kind: *kind, kinds: *kinds, anchor: *dest }, here, &mut nodes, &mut member, &mut born);
                    }
                }
                // A class instance, from its last field's first store on.
                MirInst::Alloc { dest, kind: kind @ MirAllocKind::Object { type_id, .. }, kinds, .. } if values.contains_key(type_id) && !f.debug_keep && !f.keep_lines => {
                    if let Some(init) = first_stores(f, bi, ii, &used) {
                        let n = nodes.len();
                        for d in &init.dests {
                            let Some((_, MirInst::HeapFieldStore { index, .. })) = defs.get(d) else { unreachable!("a field store") };
                            init_of.insert(*d, (n, *index as usize));
                        }
                        let anchor = *init.dests.last().expect("a field");
                        add(*dest, Src::Alloc { items: words_of(&init.values), kind: *kind, kinds: *kinds, anchor }, (bi, init.last as isize), &mut nodes, &mut member, &mut born);
                        inits.insert(n, init.dests);
                    }
                }
                MirInst::Phi { dest, ty, .. } if object_word(*ty) => {
                    add(*dest, Src::Phi(Vec::new()), (bi, -1), &mut nodes, &mut member, &mut born);
                }
                MirInst::Call { dest, dest_hi, dest_more, target, args } => {
                    call_of.insert(*dest, calls.len());
                    let tail = f.tail_targets.contains(target) && matches!(&b.term, Some(Terminator::Return { lo: Some(v), .. }) if v == dest);
                    calls.push(CallSite {
                        dest: *dest,
                        callee: by_label.get(target).copied(),
                        args: args.clone(),
                        nodes: vec![None; args.len()],
                        one_word: dest_hi.is_none(),
                        words: 1 + usize::from(dest_hi.is_some()) + dest_more.len(),
                        block: bi,
                        tail,
                    });
                    if dest_hi.is_none() && object_word(f.ty(*dest)) {
                        add(*dest, Src::Call(calls.len() - 1), here, &mut nodes, &mut member, &mut born);
                    }
                }
                MirInst::Cast { kind: MirCastKind::Word, dest, src, .. } if f.ty(*dest) == MirTy::NicheOpt && is_zero(*src) => {
                    add(*dest, Src::None, here, &mut nodes, &mut member, &mut born);
                }
                MirInst::Bin { dest, op: MirBinOp::BitOr, lhs, rhs, .. } if f.ty(*dest) == MirTy::NicheRes => {
                    if let Some(payload) = with_one(*lhs, *rhs).filter(|p| f.ty(*p).is_heap_word()) {
                        add(*dest, Src::Err { payload }, here, &mut nodes, &mut member, &mut born);
                    }
                }
                _ => {}
            }
        }
    }
    // Casts and barriers join their source's node, and an object word an
    // item load reads from a node is a node of its own, as is what a
    // copy-on-write unique gives, to a fixed point (a cast of a cast, an
    // item of an item).
    loop {
        let mut grew = false;
        for (bi, ii, i) in f.blocks.iter().enumerate().flat_map(|(bi, b)| b.insts.iter().enumerate().map(move |(ii, i)| (bi, ii as isize, i))) {
            let (dest, src) = match i {
                MirInst::Cast { kind: MirCastKind::Word, dest, src, .. } => (*dest, *src),
                MirInst::GcBarrier { dest, object, .. } => (*dest, *object),
                // A share is its object's word: what is written through
                // either name is made unique first.
                MirInst::Cow { dest, src, unique: false, field: None } | MirInst::Cow { dest, src, unique: true, field: Some(_) } => (*dest, *src),
                MirInst::Cow { dest, src, unique: true, field: None } if !member.contains_key(dest) => {
                    if let Some(&parent) = member.get(src)
                        && f.ty(*src) == MirTy::HeapRef
                    {
                        add(*dest, Src::Copy { parent, dest: *dest, share: true }, (bi, ii), &mut nodes, &mut member, &mut born);
                        grew = true;
                    }
                    continue;
                }
                MirInst::ProductLoad { dest, object, slot } if object_word(f.ty(*dest)) && !member.contains_key(dest) => {
                    if let Some(&parent) = member.get(object) {
                        add(*dest, Src::Item { parent, slot: *slot as usize }, (bi, ii), &mut nodes, &mut member, &mut born);
                        grew = true;
                    }
                    continue;
                }
                MirInst::MatchPayload { dest, scrutinee, index } if object_word(f.ty(*dest)) && !member.contains_key(dest) => {
                    if let Some(&parent) = member.get(scrutinee) {
                        let tag = vtag(f, &preds, &block_of, &member, *dest, parent);
                        add(*dest, Src::VItem { parent, tag, slot: *index as usize }, (bi, ii), &mut nodes, &mut member, &mut born);
                        grew = true;
                    }
                    continue;
                }
                MirInst::Bin { dest, op: MirBinOp::Xor, lhs, rhs, .. } if !member.contains_key(dest) => {
                    if let Some(parent) = with_one(*lhs, *rhs).and_then(|a| member.get(&a).copied())
                        && nodes[parent].res
                    {
                        add(*dest, Src::ErrOf { parent }, (bi, ii), &mut nodes, &mut member, &mut born);
                        grew = true;
                    }
                    continue;
                }
                _ => continue,
            };
            if let Some(&n) = member.get(&src)
                && !member.contains_key(&dest)
            {
                member.insert(dest, n);
                nodes[n].members.push(dest);
                nodes[n].niche |= f.ty(dest) == MirTy::NicheOpt;
                nodes[n].res |= f.ty(dest) == MirTy::NicheRes;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let objects = nodes.len();
    // The writes of each object past its making, each a node of its own.
    let mut ver = Versions { preds: f.preds(), defs: HashMap::default(), start: HashMap::default(), phis: Vec::new() };
    let mut written = vec![false; objects];
    // `(object, node, block, index)`, in order.
    let mut steps: Vec<(usize, usize, usize, isize)> = Vec::new();
    let mut set_at: HashMap<(usize, usize), usize> = HashMap::default();
    let mut out_at: HashMap<(usize, usize), usize> = HashMap::default();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            let mut step = |n: usize, src: Src, nodes: &mut Vec<Node>| {
                let node = nodes.len();
                let (niche, res) = (nodes[n].niche, nodes[n].res);
                nodes.push(Node { members: Vec::new(), src, uses: Vec::new(), other: false, niche, res });
                written[n] = true;
                steps.push((n, node, bi, ii as isize));
                node
            };
            match i {
                MirInst::HeapFieldStore { dest, object, value, index, .. } if !init_of.contains_key(dest) => {
                    if let Some(&n) = member.get(object) {
                        if used.contains(dest) || member.get(value) == Some(&n) {
                            nodes[n].other = true;
                        }
                        let node = step(n, Src::Set { parent: n, slot: *index as usize, value: *value, inner: None, dest: *dest }, &mut nodes);
                        set_at.insert((bi, ii), node);
                    }
                }
                MirInst::Cow { dest, src, unique: true, field: Some(slot) } => {
                    if let Some(&n) = member.get(src) {
                        let node = step(n, Src::Renew { parent: n, slot: *slot as usize, dest: *dest }, &mut nodes);
                        set_at.insert((bi, ii), node);
                    }
                }
                MirInst::Call { dest, args, .. } => {
                    let c = call_of[dest];
                    let Some(t) = calls[c].callee else { continue };
                    for (j, a) in args.iter().enumerate() {
                        let Some(&n) = member.get(a) else { continue };
                        if writes[t].get(j).is_none_or(|w| w.any == 0) {
                            continue;
                        }
                        // Two names of one object in one call, one written.
                        if args.iter().filter(|o| member.get(o) == Some(&n)).count() > 1 {
                            nodes[n].other = true;
                        }
                        let node = step(n, Src::Out { parent: n, call: c, j }, &mut nodes);
                        out_at.insert((c, j), node);
                    }
                }
                _ => {}
            }
        }
    }
    let looped_entry = !ver.preds[f.entry.index()].is_empty();
    for n in (0..objects).filter(|&n| written[n]) {
        ver.defs.entry((n, born[n].0)).or_default().push((born[n].1, n));
        // Written through its item, an object shows its holder the write:
        // it stays an object in the holder's word.
        if !matches!(nodes[n].src, Src::Alloc { .. } | Src::Param(_) | Src::Call(_) | Src::Phi(_) | Src::Copy { .. }) || looped_entry && matches!(nodes[n].src, Src::Param(_)) {
            nodes[n].other = true;
        }
    }
    for &(n, node, b, i) in &steps {
        ver.defs.entry((n, b)).or_default().push((i, node));
    }
    for ds in ver.defs.values_mut() {
        ds.sort_by_key(|&(i, _)| i);
    }
    // Every place an object is read, so that each φ it needs is there
    // before they are simplified.
    let mut reads: Vec<(usize, usize, isize)> = Vec::new();
    // Frees and `keepalive`s, which see no write.
    let mut frees: Vec<(usize, usize, isize)> = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            if let MirInst::Phi { args, .. } = i {
                reads.extend(args.iter().filter_map(|(p, a)| Some((*member.get(a)?, p.index(), END))));
            } else if let MirInst::FreeEarly { value, .. } | MirInst::ClearWord { value, .. } | MirInst::KeepAlive { value, .. } = i {
                frees.extend(member.get(value).map(|&n| (n, bi, ii as isize)));
            } else if let (true, MirInst::HeapFieldStore { value, .. }) = (init_of.contains_key(&i.dest()), i) {
                // A store that builds an object reads only what it stores.
                reads.extend(member.get(value).map(|&n| (n, bi, ii as isize)));
            } else {
                reads.extend(i.operands().iter().filter_map(|a| Some((*member.get(a)?, bi, ii as isize))));
            }
        }
        for u in b.term.iter().flat_map(|t| t.uses()) {
            reads.extend(member.get(&u).map(|&n| (n, bi, END)));
        }
    }
    let returns: Vec<usize> = f.blocks.iter().enumerate().filter(|(_, b)| matches!(b.term, Some(Terminator::Return { .. }))).map(|(bi, _)| bi).collect();
    let given: Vec<(usize, usize)> = params.iter().enumerate().filter_map(|(j, p)| Some((j, (*p)?))).filter(|&(j, _)| writes[at][j].any != 0).collect();
    reads.extend(given.iter().flat_map(|&(_, n)| returns.iter().map(move |&bi| (n, bi, END))));
    for &(n, b, i) in reads.iter().chain(&frees).filter(|(n, ..)| written[*n]) {
        ver.at(&mut nodes, n, b, i);
    }
    let is = ver.simplify(&mut nodes);
    let phis = ver.phis.clone();
    // The node of `v` before instruction `i` of block `b`.
    let mut node_at = |v: ValueId, b: usize, i: isize, nodes: &mut Vec<Node>| -> Option<usize> {
        let n = *member.get(&v)?;
        Some(if written[n] { is[ver.at(nodes, n, b, i)] } else { n })
    };
    for &(n, node, b, i) in &steps {
        let any = nodes[n].members[0];
        let from = node_at(any, b, i, &mut nodes).expect("a member");
        if let Src::Set { parent, .. } | Src::Renew { parent, .. } | Src::Out { parent, .. } = &mut nodes[node].src {
            *parent = from;
        }
        nodes[from].uses.push(Use::Next(node));
    }
    for &(n, _) in &phis {
        let Src::Phi(args) = nodes[n].src.clone() else { continue };
        for (_, a) in args {
            nodes[a].uses.push(Use::Phi(n));
        }
    }
    let mut tests = HashMap::default();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            let at = ii as isize;
            match i {
                MirInst::HeapFieldStore { dest, value, .. } if init_of.contains_key(dest) => {
                    let (parent, slot) = init_of[dest];
                    let inner = node_at(*value, bi, at, &mut nodes);
                    if let Src::Alloc { items, .. } = &mut nodes[parent].src {
                        items[slot].1 = inner;
                    }
                    if let Some(n) = inner {
                        nodes[n].uses.push(Use::Within { parent, slot });
                    }
                    continue;
                }
                MirInst::HeapFieldStore { value, index, .. } if set_at.contains_key(&(bi, ii)) => {
                    let parent = set_at[&(bi, ii)];
                    let v = node_at(*value, bi, at, &mut nodes);
                    if let Src::Set { inner, .. } = &mut nodes[parent].src {
                        *inner = v;
                    }
                    if let Some(n) = v {
                        nodes[n].uses.push(Use::Within { parent, slot: *index as usize });
                    }
                    continue;
                }
                MirInst::Cow { unique: true, field: Some(_), .. } if set_at.contains_key(&(bi, ii)) => continue,
                MirInst::Cow { dest, src, unique: true, field: None } if member.get(dest).is_some_and(|&n| matches!(nodes[n].src, Src::Copy { dest: d, .. } if d == *dest)) => {
                    let n = member[dest];
                    let from = node_at(*src, bi, at, &mut nodes).expect("a member");
                    if let Src::Copy { parent, .. } = &mut nodes[n].src {
                        *parent = from;
                    }
                    nodes[from].uses.push(Use::Next(n));
                    continue;
                }
                MirInst::Cast { kind: MirCastKind::Word, dest, src, .. } if member.contains_key(src) && member.get(dest) == member.get(src) => continue,
                MirInst::GcBarrier { dest, object, .. } if member.contains_key(object) && member.get(dest) == member.get(object) => continue,
                MirInst::Cow { dest, src, unique: false, field: None } if member.contains_key(src) && member.get(dest) == member.get(src) => continue,
                MirInst::Cast { dest, .. } if member.get(dest).is_some_and(|&n| matches!(nodes[n].src, Src::None) && nodes[n].members[0] == *dest) => continue,
                MirInst::Bin { dest, .. } if member.get(dest).is_some_and(|&n| matches!(nodes[n].src, Src::Err { .. }) && nodes[n].members[0] == *dest) => {
                    let parent = member[dest];
                    if let Src::Err { payload } = nodes[parent].src
                        && let Some(n) = node_at(payload, bi, at, &mut nodes)
                    {
                        nodes[n].uses.push(Use::ErrIn { parent });
                    }
                    continue;
                }
                MirInst::Bin { dest, op: MirBinOp::Xor, lhs, rhs, .. } if member.get(dest).is_some_and(|&n| matches!(nodes[n].src, Src::ErrOf { .. }) && nodes[n].members[0] == *dest) => {
                    let a = with_one(*lhs, *rhs).expect("an Err payload's word");
                    let n = node_at(a, bi, at, &mut nodes).expect("a member");
                    nodes[n].uses.push(Use::ErrPayload { dest: *dest });
                    continue;
                }
                MirInst::Bin { dest, op: MirBinOp::BitAnd, lhs, rhs, .. } if with_one(*lhs, *rhs).is_some_and(|a| member.get(&a).is_some_and(|&n| nodes[n].res)) => {
                    let a = with_one(*lhs, *rhs).expect("a Result's word");
                    let n = node_at(a, bi, at, &mut nodes).expect("a member");
                    nodes[n].uses.push(Use::ErrBit { dest: *dest });
                    continue;
                }
                MirInst::ProductLoad { dest, object, slot } if member.contains_key(object) => {
                    let n = node_at(*object, bi, at, &mut nodes).expect("a member");
                    if let Some(&m) = member.get(dest)
                        && let Src::Item { parent, .. } = &mut nodes[m].src
                    {
                        *parent = n;
                    }
                    nodes[n].uses.push(Use::Load { dest: *dest, slot: *slot as usize });
                    continue;
                }
                MirInst::MatchPayload { dest, scrutinee, index } if member.contains_key(scrutinee) => {
                    let tag = vtag(f, &preds, &block_of, &member, *dest, member[scrutinee]);
                    let n = node_at(*scrutinee, bi, at, &mut nodes).expect("a member");
                    if let Some(&m) = member.get(dest)
                        && let Src::VItem { parent, .. } = &mut nodes[m].src
                    {
                        *parent = n;
                    }
                    nodes[n].uses.push(Use::VLoad { dest: *dest, tag, slot: *index as usize });
                    continue;
                }
                MirInst::Alloc { dest, elems, kind, .. } if member.get(dest).is_some_and(|&n| matches!(nodes[n].src, Src::Alloc { .. })) => {
                    let parent = member[dest];
                    for (slot, e) in elems.iter().enumerate() {
                        let inner = node_at(*e, bi, at, &mut nodes);
                        if let Src::Alloc { items, .. } = &mut nodes[parent].src {
                            items[slot].1 = inner;
                        }
                        if let Some(n) = inner {
                            nodes[n].uses.push(match *kind {
                                MirAllocKind::Enum { tag } if *kind != MirAllocKind::TUPLE => Use::VWithin { parent, tag, slot },
                                _ => Use::Within { parent, slot },
                            });
                        }
                    }
                    continue;
                }
                MirInst::FreeEarly { dest, value, .. } | MirInst::ClearWord { dest, value } | MirInst::KeepAlive { dest, value } if member.contains_key(value) && !used.contains(dest) => {
                    let keep = !matches!(i, MirInst::ClearWord { .. });
                    let n = node_at(*value, bi, at, &mut nodes).expect("a member");
                    nodes[n].uses.push(Use::Drop { dest: *dest, keep });
                    continue;
                }
                MirInst::Phi { dest, args, .. } if member.contains_key(dest) => {
                    let p = member[dest];
                    let from: Option<Vec<(BlockId, usize)>> = args.iter().map(|(b, a)| Some((*b, node_at(*a, b.index(), END, &mut nodes)?))).collect();
                    match from {
                        Some(from) => {
                            for &(_, n) in &from {
                                nodes[n].uses.push(Use::Phi(p));
                            }
                            nodes[p].src = Src::Phi(from);
                        }
                        // Something else comes in on some way: an object.
                        None => {
                            for (b, a) in args {
                                if let Some(n) = node_at(*a, b.index(), END, &mut nodes) {
                                    nodes[n].uses.push(Use::Phi(p));
                                }
                            }
                            nodes[p].src = Src::Unknown;
                        }
                    }
                    continue;
                }
                MirInst::Unary { op: MirUnaryOp::Not, dest, src } if member.contains_key(src) && f.ty(*dest) == MirTy::Bool => {
                    let n = node_at(*src, bi, at, &mut nodes).expect("a member");
                    nodes[n].uses.push(Use::Test);
                    tests.insert(*dest, n);
                    continue;
                }
                MirInst::Call { dest, args, .. } => {
                    let c = call_of[dest];
                    for (j, a) in args.iter().enumerate() {
                        let n = node_at(*a, bi, at, &mut nodes);
                        calls[c].nodes[j] = n;
                        if let Some(n) = n {
                            nodes[n].uses.push(Use::Arg { call: c, j });
                        }
                    }
                    continue;
                }
                // A φ of a plain word reads each operand at the end of the
                // block it comes from (#3798).
                MirInst::Phi { args, .. } => {
                    for (b, a) in args {
                        if let Some(n) = node_at(*a, b.index(), END, &mut nodes) {
                            nodes[n].other = true;
                        }
                    }
                    continue;
                }
                _ => {}
            }
            for o in i.operands() {
                if let Some(n) = node_at(o, bi, at, &mut nodes) {
                    nodes[n].other = true;
                }
            }
        }
    }
    let mut rets = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let Some(t) = &b.term else { continue };
        if let Terminator::Return { lo: Some(v), hi: None, more } = t
            && more.is_empty()
        {
            let site = if let Some(n) = node_at(*v, bi, END, &mut nodes) {
                nodes[n].uses.push(Use::Ret);
                RetSite::Node(n)
            } else if f.ret_ty == Some(MirTy::NicheOpt) && f.const_i64(through_casts(f, *v)) == Some(0) {
                RetSite::None
            } else {
                RetSite::Other
            };
            rets.push((bi, site));
            continue;
        }
        if matches!(t, Terminator::Return { .. }) {
            rets.push((bi, RetSite::Other));
        }
        if let Terminator::JumpIfMatch { scrutinee, tag, .. } = t
            && let Some(n) = node_at(*scrutinee, bi, END, &mut nodes)
        {
            nodes[n].uses.push(Use::Match { block: bi, tag: *tag });
            continue;
        }
        for u in t.uses() {
            if let Some(n) = node_at(u, bi, END, &mut nodes) {
                nodes[n].other = true;
            }
        }
    }
    let mut gives = Vec::new();
    if !given.is_empty() {
        for &bi in &returns {
            let at_end = given
                .iter()
                .map(|&(j, p)| {
                    let n = node_at(nodes[p].members[0], bi, END, &mut nodes).expect("a member");
                    nodes[n].uses.push(Use::Give);
                    (j, n)
                })
                .collect();
            gives.push((bi, at_end));
        }
    }
    let own_result: Vec<bool> = calls.iter().map(|c| c.callee.is_some_and(|t| !back[t])).collect();
    check_names(f, &mut nodes, &member, &written, &reads, &born, &own_result);
    let wide_ret = twin && f.ret_ty.is_some_and(object_word) && f.ret_hi_ty.is_none() && f.ret_more_tys.is_empty();
    let wanted = wanted(&nodes);
    Body { nodes, member, calls, rets, params, writes: writes[at].clone(), gives, phis, outs: out_at, tests, inits, twinnable: twin, wide_ret, wanted }
}

/// Keep what more than one name may write or see written: an object a φ
/// passes on, still read past the φ or passed to another φ beside it, when
/// either is written (the φ also by way of the φs it goes on to), and a
/// parameter a written φ may hold (the caller would not see the write).
/// A copy whose source nothing else names or reads again is the object
/// itself ([`Src::Copy`]'s `share`). `own_result`: per call, whether its
/// result is never one of its arguments' objects.
fn check_names(f: &MirFunc, nodes: &mut [Node], member: &HashMap<ValueId, usize>, written: &[bool], reads: &[(usize, usize, isize)], born: &[(usize, isize)], own_result: &[bool]) {
    let copies: Vec<(usize, ValueId)> = nodes.iter().enumerate().filter_map(|(n, node)| if let Src::Copy { dest, .. } = node.src { Some((n, dest)) } else { None }).collect();
    if copies.is_empty() && !written.contains(&true) {
        return;
    }
    let mut read: HashMap<(usize, usize), Vec<isize>> = HashMap::default();
    for &(n, b, i) in reads {
        read.entry((n, b)).or_default().push(i);
    }
    // Object `n` is read at or after index `from` of block `b`, before it
    // is made again.
    let live = |n: usize, b: usize, from: isize| -> bool {
        let mut seen = HashSet::default();
        let mut work = vec![(b, from)];
        while let Some((b, from)) = work.pop() {
            let until = if born[n].0 == b && born[n].1 >= from { born[n].1 } else { END };
            if read.get(&(n, b)).into_iter().flatten().any(|&i| i >= from && (i < until || until == END)) {
                return true;
            }
            if until == END
                && let Some(t) = &f.blocks[b].term
            {
                work.extend(t.successors().map(|s| s.index()).filter(|s| seen.insert(*s)).map(|s| (s, -1)));
            }
        }
        false
    };
    // Each object φ: its block, and the objects it joins.
    let mut phis: BTreeMap<usize, (usize, Vec<usize>)> = BTreeMap::new();
    // The φs an object goes to over one edge: more than one is as many names.
    let mut beside: BTreeMap<(usize, BlockId, usize), Vec<usize>> = BTreeMap::new();
    let mut shared: HashSet<usize> = HashSet::default();
    let mut copied: HashMap<ValueId, (usize, isize, usize)> = HashMap::default();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            match i {
                MirInst::Phi { dest, args, .. } => {
                    if let Some(&z) = member.get(dest) {
                        phis.insert(z, (bi, args.iter().filter_map(|(_, a)| member.get(a).copied()).collect()));
                        for (p, a) in args {
                            if let Some(&a) = member.get(a) {
                                beside.entry((bi, *p, a)).or_default().push(z);
                            }
                        }
                    }
                }
                MirInst::Cow { src, unique: false, .. } => shared.extend(member.get(src)),
                MirInst::Cow { dest, src, unique: true, field: None } => {
                    if let Some(&a) = member.get(src) {
                        copied.insert(*dest, (bi, ii as isize, a));
                    }
                }
                _ => {}
            }
        }
    }
    // The objects each call may hand back, under another name: by call, and
    // how many calls each goes to.
    let mut handed: Vec<Vec<usize>> = Vec::new();
    let mut names: HashMap<usize, usize> = HashMap::default();
    for i in f.blocks.iter().flat_map(|b| &b.insts) {
        let MirInst::Call { dest, args, .. } = i else { continue };
        let own = own_result[handed.len()] || !object_word(f.ty(*dest));
        handed.push(if own { Vec::new() } else { args.iter().filter_map(|a| member.get(a).copied()).collect() });
        for &a in handed.last().expect("just pushed") {
            *names.entry(a).or_default() += 1;
        }
    }
    if written.contains(&true) {
        // A parameter reaches a written φ.
        let mut from_param: HashSet<usize> = (0..born.len()).filter(|&n| matches!(nodes[n].src, Src::Param(_))).collect();
        loop {
            let before = from_param.len();
            for (z, (_, args)) in &phis {
                if args.iter().any(|a| from_param.contains(a)) {
                    from_param.insert(*z);
                }
            }
            if from_param.len() == before {
                break;
            }
        }
        // Written itself, or as a φ it goes on to.
        let mut later: Vec<bool> = written.to_vec();
        loop {
            let mut grew = false;
            for (&z, (_, args)) in &phis {
                for &a in args {
                    grew |= later[z] && !std::mem::replace(&mut later[a], true);
                }
            }
            if !grew {
                break;
            }
        }
        for zs in beside.values().filter(|zs| zs.len() > 1 && zs.iter().any(|&z| later[z])) {
            for &z in zs {
                nodes[z].other = true;
            }
        }
        for (&z, (bi, args)) in &phis {
            for &a in args {
                if a != z && (later[z] || written[a]) && (from_param.contains(&a) || live(a, *bi, 0)) {
                    nodes[a].other = true;
                    nodes[z].other = true;
                }
            }
        }
    }
    'copies: for (n, dest) in copies {
        let Some(&(b, i, src)) = copied.get(&dest) else { continue };
        // What the source may be: one object at a time, no other name's.
        // One a call handed back is what it was given, whose name ends there.
        let mut of = vec![src];
        let mut given: HashSet<usize> = HashSet::default();
        let mut at = 0;
        while at < of.len() {
            let a = of[at];
            at += 1;
            let own = match nodes[a].src {
                Src::Alloc { .. } | Src::Copy { .. } => true,
                Src::Call(c) => {
                    given.extend(&handed[c]);
                    of.extend(handed[c].iter().filter(|x| !of.contains(x)).copied().collect::<Vec<_>>());
                    true
                }
                Src::Phi(_) => phis.get(&a).is_some_and(|(bi, args)| {
                    of.extend(args.iter().filter(|x| !of.contains(x)).copied().collect::<Vec<_>>());
                    args.iter().all(|&x| x == a || !live(x, *bi, 0))
                }),
                _ => false,
            };
            if !own || shared.contains(&a) || names.get(&a).copied().unwrap_or(0) > usize::from(given.contains(&a)) || a != n && live(a, b, i + 1) {
                continue 'copies;
            }
        }
        if let Src::Copy { share, .. } = &mut nodes[n].src {
            *share = false;
        }
    }
}

/// [`Body::wanted`]: each node's group (joined by φs and nesting) meets a
/// call edge or a φ, or is a class instance (nothing else takes one apart).
fn wanted(nodes: &[Node]) -> Vec<bool> {
    let mut group: Vec<usize> = (0..nodes.len()).collect();
    fn find(g: &mut [usize], mut x: usize) -> usize {
        while g[x] != x {
            g[x] = g[g[x]];
            x = g[x];
        }
        x
    }
    let join = |a: usize, b: usize, group: &mut Vec<usize>| {
        let (a, b) = (find(group, a), find(group, b));
        group[a] = b;
    };
    for (n, node) in nodes.iter().enumerate() {
        if let Src::Item { parent, .. } | Src::ErrOf { parent } | Src::VItem { parent, .. } = node.src {
            join(n, parent, &mut group);
        }
        for u in &node.uses {
            match *u {
                Use::Phi(p) | Use::Next(p) | Use::Within { parent: p, .. } | Use::VWithin { parent: p, .. } | Use::ErrIn { parent: p } => join(n, p, &mut group),
                _ => {}
            }
        }
    }
    let mut hit = vec![false; nodes.len()];
    for (n, node) in nodes.iter().enumerate() {
        if matches!(node.src, Src::Param(_) | Src::Call(_) | Src::Phi(_) | Src::Alloc { kind: MirAllocKind::Object { .. }, .. }) || node.uses.iter().any(|u| matches!(u, Use::Arg { .. } | Use::Ret)) {
            let g = find(&mut group, n);
            hit[g] = true;
        }
    }
    (0..nodes.len()).map(|n| hit[find(&mut group, n)]).collect()
}

/// A slot whose words several nodes share: a node, a body's parameter, a
/// body's result.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Key {
    Node(usize, usize),
    Param(usize, usize),
    Ret(usize),
}

/// A class's tuple: per item, the class of the item and its word type as a
/// leaf, and the tuple's kind and per-item word kinds.
#[derive(Clone, Debug)]
struct Tuple {
    slots: Vec<(usize, MirTy, u8)>,
    kind: MirAllocKind,
}

/// A class of [`Key`]s (and of tuple items) that must agree on their words.
#[derive(Clone, Debug, Default)]
struct Class {
    tuple: Option<Tuple>,
    niche: Option<bool>,
    /// A `Result`'s class: its tuple is the `Ok` payload's.
    res: Option<bool>,
    /// A `Result`'s `Err` payload: its class and its word type as a leaf.
    err: Option<(usize, MirTy)>,
    /// An enum object's variants: each one's payload, as a tuple's items.
    variants: BTreeMap<u32, Tuple>,
    bad: bool,
    /// Some member stays an object (an item that is no node, a read the
    /// pass does not take): the class is never nested in another's words.
    fixed: bool,
}

impl Class {
    fn set_niche(&mut self, niche: bool) {
        match self.niche {
            Some(n) if n != niche => self.bad = true,
            _ => self.niche = Some(niche),
        }
    }

    fn set_res(&mut self, res: bool) {
        match self.res {
            Some(r) if r != res => self.bad = true,
            _ => self.res = Some(res),
        }
    }
}

struct Classes {
    parent: Vec<usize>,
    data: Vec<Class>,
    index: HashMap<Key, usize>,
}

impl Classes {
    fn fresh(&mut self, c: Class) -> usize {
        let n = self.parent.len();
        self.parent.push(n);
        self.data.push(c);
        n
    }

    fn id(&mut self, k: Key) -> usize {
        if let Some(&i) = self.index.get(&k) {
            return i;
        }
        let n = self.fresh(Class::default());
        self.index.insert(k, n);
        n
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    /// Join two classes, and their tuples' items pairwise, at any depth.
    fn unify(&mut self, a: usize, b: usize) {
        let mut work = vec![(a, b)];
        while let Some((a, b)) = work.pop() {
            let (a, b) = (self.find(a), self.find(b));
            if a == b {
                continue;
            }
            self.parent[a] = b;
            let ca = std::mem::take(&mut self.data[a]);
            let cb = &mut self.data[b];
            cb.bad |= ca.bad;
            cb.fixed |= ca.fixed;
            if let Some(n) = ca.niche {
                cb.set_niche(n);
            }
            if let Some(r) = ca.res {
                cb.set_res(r);
            }
            for (tag, t) in ca.variants {
                match cb.variants.get_mut(&tag) {
                    None => {
                        cb.variants.insert(tag, t);
                    }
                    Some(u) => {
                        if t.slots.len() != u.slots.len() {
                            cb.bad = true;
                            continue;
                        }
                        for (k, &(s, ty, kind)) in t.slots.iter().enumerate() {
                            let (us, uty, ukind) = u.slots[k];
                            match join_word(ty, uty) {
                                Some(j) => u.slots[k] = (us, j, if kind == ukind { kind } else { common::WORD_UNKNOWN }),
                                None => cb.bad = true,
                            }
                            work.push((s, us));
                        }
                    }
                }
            }
            if cb.tuple.is_some() && !cb.variants.is_empty() {
                cb.bad = true;
            }
            match (ca.err, &mut cb.err) {
                (None, _) => {}
                (Some(e), slot @ None) => *slot = Some(e),
                (Some((c, ty)), Some((uc, uty))) => {
                    match union_word(ty, *uty) {
                        Some(j) => *uty = j,
                        None => cb.bad = true,
                    }
                    work.push((c, *uc));
                }
            }
            match (ca.tuple, &mut cb.tuple) {
                (None, _) => {}
                (Some(t), slot @ None) => *slot = Some(t),
                (Some(t), Some(u)) => {
                    if t.slots.len() != u.slots.len() || t.kind != u.kind {
                        cb.bad = true;
                        continue;
                    }
                    for (k, &(s, ty, kind)) in t.slots.iter().enumerate() {
                        let (us, uty, ukind) = u.slots[k];
                        match join_word(ty, uty) {
                            Some(j) => u.slots[k] = (us, j, if kind == ukind { kind } else { common::WORD_UNKNOWN }),
                            None => cb.bad = true,
                        }
                        work.push((s, us));
                    }
                }
            }
        }
    }

    fn union(&mut self, a: Key, b: Key) {
        let (a, b) = (self.id(a), self.id(b));
        self.unify(a, b);
    }

    fn of(&mut self, k: Key) -> usize {
        let i = self.id(k);
        self.find(i)
    }

    /// The class of item `slot` of class `c`'s tuple.
    fn slot(&mut self, c: usize, slot: usize) -> Option<usize> {
        let c = self.find(c);
        let s = self.data[c].tuple.as_ref()?.slots.get(slot)?.0;
        Some(self.find(s))
    }

    /// The class of payload `slot` of class `c`'s variant `tag` names, when
    /// it names one of `c`'s variants.
    fn vslot(&mut self, c: usize, tag: &VTag, slot: usize) -> Option<usize> {
        let c = self.find(c);
        let tags: Vec<u32> = self.data[c].variants.keys().copied().collect();
        let t = tag.among(&tags)?;
        let s = self.data[c].variants.get(&t)?.slots.get(slot)?.0;
        Some(self.find(s))
    }
}

/// A class's words, flattened.
#[derive(Clone, Debug)]
struct Lay {
    words: Vec<MirTy>,
    /// Per item of the tuple, where its words are.
    slots: Vec<Slot>,
    /// An `Option` of the tuple: its last word is `Some`'s flag.
    niche: bool,
    /// A `Result` of the tuple (its `Ok`): its last word is `Ok`'s flag,
    /// and its `Err` payload shares the word at `err` with an `Ok` leaf.
    res: Option<usize>,
    /// An enum object: per variant, where its payload's words are (its
    /// `slots`), over words the variants share where their types agree;
    /// its last word is the variant's tag.
    variants: Option<BTreeMap<u32, Vec<Slot>>>,
    kind: MirAllocKind,
    kinds: common::PackedKinds,
    /// It and every tuple nested in it can be built again from the words
    /// with no branch (no `Option` in it).
    rebuild: bool,
}

#[derive(Clone, Debug)]
enum Slot {
    /// One word, at this index.
    Leaf(usize),
    /// A tuple nested in place: its words start at `at`.
    Nested { at: usize, lay: Rc<Lay> },
}

/// Class `c`'s words: its tuple's items' leaves, a nested tuple's in place,
/// within the budget (one rule at any depth). A tuple whose nested words do
/// not fit keeps its items as one word each.
fn layout(cls: &mut Classes, c: usize, memo: &mut HashMap<usize, Option<Rc<Lay>>>, busy: &mut HashSet<usize>) -> Option<Rc<Lay>> {
    let c = cls.find(c);
    if let Some(l) = memo.get(&c) {
        return l.clone();
    }
    // A class nested in itself has no finite words.
    if !busy.insert(c) {
        return None;
    }
    let class = cls.data[c].clone();
    let out = (|| {
        if class.bad {
            return None;
        }
        if !class.variants.is_empty() {
            if class.niche == Some(true) || class.res == Some(true) {
                return None;
            }
            return enum_layout(cls, &class.variants, memo, busy);
        }
        let t = class.tuple?;
        let niche = class.niche == Some(true);
        let res = class.res == Some(true);
        if niche && res || !matches!(t.kind, MirAllocKind::Object { .. }) && t.kind != MirAllocKind::TUPLE {
            return None;
        }
        // An `Err` that is never made, or a `Result` with no `Err` payload
        // type, has no word to share.
        let err = if res { Some(class.err?.1) } else { None };
        let inner: Vec<Option<Rc<Lay>>> = t
            .slots
            .iter()
            .map(|&(s, _, _)| {
                let s = cls.find(s);
                if cls.data[s].fixed || cls.data[s].tuple.is_none() { None } else { layout(cls, s, memo, busy) }
            })
            .collect();
        let kinds = common::pack_word_kinds(t.slots.iter().map(|&(_, _, k)| k));
        // A tuple has two items at least; a class may have one field.
        let least = if t.kind == MirAllocKind::TUPLE { 2 } else { 1 };
        for nest in [true, false] {
            let mut words = Vec::new();
            let mut slots = Vec::new();
            let mut rebuild = !niche && !res;
            for (k, &(_, ty, _)) in t.slots.iter().enumerate() {
                match inner[k].as_ref().filter(|_| nest) {
                    Some(l) => {
                        slots.push(Slot::Nested { at: words.len(), lay: l.clone() });
                        words.extend(l.words.iter().copied());
                        rebuild &= l.rebuild;
                    }
                    None => {
                        slots.push(Slot::Leaf(words.len()));
                        words.push(ty);
                    }
                }
            }
            if niche {
                words.push(MirTy::Bool);
            }
            // The `Err` payload rides a leaf of the `Ok`'s: one of its own
            // type if there is one, else the first it can share. A leaf of a
            // nested tuple is its tuple's word too, so it is shared only as
            // it is.
            let mut res_at = None;
            if let Some(e) = err {
                let mut deep = Vec::new();
                for s in &slots {
                    if let Slot::Nested { at, lay } = s {
                        leaves(lay, *at, &mut deep);
                    }
                }
                let top = slots.iter().filter_map(|s| if let Slot::Leaf(at) = s { Some(*at) } else { None });
                let at = top
                    .clone()
                    .chain(deep.iter().copied())
                    .find(|&at| words[at] == e)
                    .or_else(|| top.clone().find(|&at| union_word(words[at], e).is_some()))
                    .or_else(|| deep.iter().copied().find(|&at| union_word(words[at], e) == Some(words[at])));
                match at {
                    Some(at) => {
                        words[at] = union_word(words[at], e).expect("a shared word");
                        res_at = Some(at);
                        words.push(MirTy::Bool);
                    }
                    None => continue,
                }
            }
            if (least..=MAX_WORDS).contains(&words.len()) {
                return Some(Rc::new(Lay { words, slots, niche, res: res_at, variants: None, kind: t.kind, kinds, rebuild }));
            }
            if !inner.iter().any(Option::is_some) {
                break;
            }
        }
        None
    })();
    busy.remove(&c);
    memo.insert(c, out.clone());
    out
}

/// An enum class's words: each variant's payload words (an object payload
/// nested in place when its class has words), laid over the words before
/// where their types agree, after them where not; then the tag word. A
/// word some variant leaves unused is zero then, so a heap word there is a
/// maybe-object word.
fn enum_layout(cls: &mut Classes, variants: &BTreeMap<u32, Tuple>, memo: &mut HashMap<usize, Option<Rc<Lay>>>, busy: &mut HashSet<usize>) -> Option<Rc<Lay>> {
    for nest in [true, false] {
        let mut words: Vec<MirTy> = Vec::new();
        let mut used: Vec<usize> = Vec::new();
        // A word of a nested payload's, whose type stays its own.
        let mut pinned: Vec<bool> = Vec::new();
        // The leaf types each word holds, in one variant or another.
        let mut held: Vec<Vec<MirTy>> = Vec::new();
        let mut placed = BTreeMap::new();
        for (&tag, t) in variants {
            let mut vw = Vec::new();
            let mut vp = Vec::new();
            let mut vs = Vec::new();
            for &(sc, ty, _) in &t.slots {
                let sc = cls.find(sc);
                let inner = if nest && !cls.data[sc].fixed && (cls.data[sc].tuple.is_some() || !cls.data[sc].variants.is_empty()) { layout(cls, sc, memo, busy) } else { None };
                match inner {
                    Some(l) => {
                        vs.push(Slot::Nested { at: vw.len(), lay: l.clone() });
                        vw.extend(l.words.iter().copied());
                        vp.extend(l.words.iter().map(|_| true));
                    }
                    None => {
                        vs.push(Slot::Leaf(vw.len()));
                        vw.push(ty);
                        vp.push(false);
                    }
                }
            }
            // Over the words so far where every type agrees (each leaf a
            // word holds still goes in it), else after them.
            let over = vw.iter().enumerate().all(|(k, &w)| {
                k >= words.len()
                    || words[k] == w
                    || !pinned[k] && !vp[k] && union_word(words[k], w).is_some_and(|u| fits(u, w) && held[k].iter().all(|&t| fits(u, t)))
            });
            let base = if over { 0 } else { words.len() };
            for (k, &w) in vw.iter().enumerate() {
                let at = base + k;
                if at < words.len() {
                    words[at] = union_word(words[at], w).expect("agreeing words");
                    used[at] += 1;
                    pinned[at] |= vp[k];
                    held[at].push(w);
                } else {
                    words.push(w);
                    used.push(1);
                    pinned.push(vp[k]);
                    held.push(vec![w]);
                }
            }
            let shift = |s: &Slot| match s {
                Slot::Leaf(at) => Slot::Leaf(base + at),
                Slot::Nested { at, lay } => Slot::Nested { at: base + at, lay: lay.clone() },
            };
            placed.insert(tag, vs.iter().map(shift).collect::<Vec<_>>());
        }
        // A word not every variant fills holds zero in the others.
        let mut ok = true;
        for (k, w) in words.iter_mut().enumerate() {
            if used[k] < variants.len() && !matches!(*w, MirTy::I64 | MirTy::F64 | MirTy::Bool | MirTy::MaybeObj | MirTy::NicheOpt) {
                match union_word(*w, MirTy::I64) {
                    Some(u) if !pinned[k] && held[k].iter().all(|&t| fits(u, t)) => *w = u,
                    _ => ok = false,
                }
            }
        }
        // A nested payload's words keep its own types: its reads and
        // φs are its words'.
        ok &= placed.values().flatten().all(|s| match s {
            Slot::Nested { at, lay } => words[*at..*at + lay.words.len()] == lay.words[..],
            Slot::Leaf(_) => true,
        });
        words.push(MirTy::I64);
        if ok && (2..=MAX_WORDS).contains(&words.len()) {
            return Some(Rc::new(Lay { words, slots: Vec::new(), niche: false, res: None, variants: Some(placed), kind: MirAllocKind::TUPLE, kinds: 0, rebuild: false }));
        }
    }
    None
}

/// Where payload `slot` of the variant `tag` names is in enum `lay`'s words.
fn vslot_of<'l>(lay: &'l Lay, tag: &VTag, slot: usize) -> Option<&'l Slot> {
    let vs = lay.variants.as_ref()?;
    let tags: Vec<u32> = vs.keys().copied().collect();
    vs.get(&tag.among(&tags)?)?.get(slot)
}

/// The leaf words of `lay`, its words from `base` on, at any depth (not a
/// nested `Option`'s or `Result`'s flag).
fn leaves(lay: &Lay, base: usize, out: &mut Vec<usize>) {
    for s in &lay.slots {
        match s {
            Slot::Leaf(at) => out.push(base + at),
            Slot::Nested { at, lay } => leaves(lay, base + at, out),
        }
    }
}

/// Build the object of `lay` from its words `ws` (nested objects first):
/// its value, `dest` when given.
fn build(f: &mut MirFunc, lay: &Lay, ws: &[ValueId], dest: Option<ValueId>, out: &mut Vec<MirInst>) -> ValueId {
    let mut elems = Vec::with_capacity(lay.slots.len());
    for s in &lay.slots {
        match s {
            Slot::Leaf(at) => elems.push(ws[*at]),
            Slot::Nested { at, lay: l } => elems.push(build(f, l, &ws[*at..*at + l.words.len()], None, out)),
        }
    }
    let d = dest.unwrap_or_else(|| new_value(f, MirTy::HeapRef));
    if let MirAllocKind::Object { .. } = lay.kind {
        // An instance is made empty, then its fields are stored.
        let fresh = new_value(f, MirTy::HeapRef);
        out.push(MirInst::Alloc { dest: fresh, kind: lay.kind, elems: Vec::new(), kinds: lay.kinds });
        out.push(MirInst::GcBarrier { dest: d, kind: MirGcKind::Safepoint, object: fresh });
        for (k, &value) in elems.iter().enumerate() {
            let stored = new_value(f, f.ty(value));
            let scalar = common::packed_word_kind(lay.kinds, k) == common::WORD_SCALAR;
            out.push(MirInst::HeapFieldStore { dest: stored, object: d, value, index: k as u32, scalar, owned: None });
        }
        return d;
    }
    out.push(MirInst::Alloc { dest: d, kind: lay.kind, elems, kinds: lay.kinds });
    d
}

/// Words `at..` of `lay`'s field `slot`: how many, from where.
fn slot_words(lay: &Lay, slot: usize) -> std::ops::Range<usize> {
    match &lay.slots[slot] {
        Slot::Leaf(at) => *at..*at + 1,
        Slot::Nested { at, lay } => *at..*at + lay.words.len(),
    }
}

/// The two ways a body runs: as itself (its parameters and result are
/// objects) and as its twin.
const ORIG: usize = 0;
const TWIN: usize = 1;

struct Program<'a> {
    bodies: &'a [NativeBody],
    info: Vec<Body>,
    /// The classes taken apart ([`MirFunc::value_objects`]).
    values: BTreeMap<u32, ValueClass>,
    /// Each node's class's words, by body and node (`None`: never words).
    lay: Vec<Vec<Option<Rc<Lay>>>>,
    param_lay: Vec<Vec<Option<Rc<Lay>>>>,
    ret_lay: Vec<Option<Rc<Lay>>>,
    // The fixpoint's answers.
    param_w: Vec<Vec<bool>>,
    ret_w: Vec<bool>,
    viable: [Vec<Vec<bool>>; 2],
    switch: [Vec<Vec<bool>>; 2],
}

impl<'a> Program<'a> {
    fn new(bodies: &'a [NativeBody]) -> Self {
        let by_label: HashMap<Label, usize> = bodies.iter().enumerate().filter_map(|(i, b)| Some((b.entry?, i))).collect();
        let mut values: BTreeMap<u32, ValueClass> = BTreeMap::new();
        for (&id, c) in bodies.iter().flat_map(|b| &b.mir.value_objects) {
            let v = values.entry(id).or_default();
            v.packs |= c.packs;
            v.drops |= c.drops;
            v.borrows |= c.borrows;
        }
        // Two fields that may each owe a `drop` run them in the object's
        // order.
        values.retain(|_, v| v.drops.count_ones() <= 1);
        let writes = param_writes(bodies, &by_label);
        let back = hands_back(bodies, &by_label);
        let info: Vec<Body> = bodies.iter().enumerate().map(|(bi, b)| read_body(bi, &b.name, &b.mir, &by_label, &values, &writes, &back)).collect();
        // Shapes: unify every edge words could cross, and each fresh
        // tuple's items with what they are made of.
        let mut cls = Classes { parent: Vec::new(), data: Vec::new(), index: HashMap::default() };
        for (bi, b) in info.iter().enumerate() {
            let f = &bodies[bi].mir;
            for (n, node) in b.nodes.iter().enumerate() {
                let k = Key::Node(bi, n);
                let id = cls.id(k);
                if node.niche {
                    let c = cls.find(id);
                    cls.data[c].set_niche(true);
                } else if !matches!(node.src, Src::None) {
                    let c = cls.find(id);
                    cls.data[c].set_niche(false);
                }
                if node.res {
                    let c = cls.find(id);
                    cls.data[c].set_res(true);
                } else if !matches!(node.src, Src::None) {
                    let c = cls.find(id);
                    cls.data[c].set_res(false);
                }
                match &node.src {
                    Src::Param(j) => cls.union(k, Key::Param(bi, *j)),
                    Src::Call(c) => {
                        if let Some(t) = b.calls[*c].callee {
                            cls.union(k, Key::Ret(t));
                        }
                    }
                    Src::Alloc { items, kind, kinds, .. } => {
                        let slots = items
                            .iter()
                            .enumerate()
                            .map(|(s, (e, inner))| {
                                let word = common::packed_word_kind(*kinds, s);
                                let c = match *inner {
                                    Some(m) => cls.id(Key::Node(bi, m)),
                                    None => cls.fresh(Class { fixed: true, ..Class::default() }),
                                };
                                (c, item_ty(f.ty(*e), word), word)
                            })
                            .collect();
                        let t = Tuple { slots, kind: *kind };
                        let t = match *kind {
                            MirAllocKind::Enum { tag } if *kind != MirAllocKind::TUPLE => cls.fresh(Class { variants: BTreeMap::from([(tag, t)]), ..Class::default() }),
                            _ => cls.fresh(Class { tuple: Some(t), ..Class::default() }),
                        };
                        cls.unify(id, t);
                    }
                    Src::Opaque => {
                        let c = cls.find(id);
                        cls.data[c].bad = true;
                    }
                    // The payload is one word, whatever it holds.
                    Src::Err { payload } => {
                        let e = cls.fresh(Class { fixed: true, ..Class::default() });
                        let r = cls.fresh(Class { res: Some(true), err: Some((e, f.ty(*payload))), ..Class::default() });
                        cls.unify(id, r);
                    }
                    _ => {}
                }
                for u in &node.uses {
                    match *u {
                        Use::Arg { call, j } => {
                            if let Some(t) = b.calls[call].callee {
                                cls.union(k, Key::Param(t, j));
                            }
                        }
                        Use::Ret => cls.union(k, Key::Ret(bi)),
                        Use::Phi(p) | Use::Next(p) => cls.union(k, Key::Node(bi, p)),
                        _ => {}
                    }
                }
            }
            if b.wide_ret {
                let c = cls.of(Key::Ret(bi));
                cls.data[c].set_niche(f.ret_ty == Some(MirTy::NicheOpt));
                cls.data[c].set_res(f.ret_ty == Some(MirTy::NicheRes));
            }
        }
        // An item load's node is its parent's item, once the parent's
        // tuple is known (an item of an item waits for its parent's).
        let mut pending: Vec<(usize, usize, usize, usize, Option<&VTag>)> = Vec::new();
        for (bi, b) in info.iter().enumerate() {
            for (n, node) in b.nodes.iter().enumerate() {
                if let Some((parent, slot)) = node.src.item() {
                    pending.push((bi, n, parent, slot, None));
                }
                if let Src::VItem { parent, ref tag, slot } = node.src {
                    pending.push((bi, n, parent, slot, Some(tag)));
                }
            }
        }
        // A stored field is what was stored, once its object's is known.
        let mut sets: Vec<(usize, usize)> = info.iter().enumerate().flat_map(|(bi, b)| b.nodes.iter().enumerate().filter(|(_, n)| matches!(n.src, Src::Set { .. })).map(move |(n, _)| (bi, n))).collect();
        loop {
            let before = pending.len() + sets.len();
            sets.retain(|&(bi, n)| {
                let Src::Set { slot, value, inner, .. } = info[bi].nodes[n].src else { return false };
                let c = cls.of(Key::Node(bi, n));
                let Some(&(s, ty, kind)) = cls.data[c].tuple.as_ref().and_then(|t| t.slots.get(slot)) else { return true };
                match join_word(ty, item_ty(bodies[bi].mir.ty(value), kind)) {
                    Some(j) => cls.data[c].tuple.as_mut().expect("an object's fields").slots[slot].1 = j,
                    None => cls.data[c].bad = true,
                }
                match inner {
                    Some(m) => {
                        let m = cls.id(Key::Node(bi, m));
                        cls.unify(m, s);
                    }
                    None => {
                        let s = cls.find(s);
                        cls.data[s].fixed = true;
                    }
                }
                false
            });
            pending.retain(|&(bi, n, parent, slot, tag)| {
                let p = cls.of(Key::Node(bi, parent));
                if cls.data[p].tuple.is_none() && cls.data[p].variants.is_empty() {
                    return true;
                }
                let s = match tag {
                    Some(tag) => cls.vslot(p, tag, slot),
                    None => cls.slot(p, slot),
                };
                match s {
                    Some(s) => {
                        let k = cls.id(Key::Node(bi, n));
                        cls.unify(k, s);
                    }
                    None => {
                        let c = cls.of(Key::Node(bi, n));
                        cls.data[c].bad = true;
                    }
                }
                false
            });
            if pending.len() + sets.len() == before {
                break;
            }
        }
        // What stays an object is never nested in another's words, and what a
        // view borrows is its owner's.
        for c in 0..cls.data.len() {
            if let Some(Tuple { slots, kind: MirAllocKind::Object { type_id, .. } }) = &cls.data[c].tuple
                && values.get(type_id).is_some_and(|v| v.borrows)
            {
                for (s, ..) in slots.clone() {
                    let s = cls.find(s);
                    cls.data[s].fixed = true;
                }
            }
        }
        for (bi, b) in info.iter().enumerate() {
            for (n, node) in b.nodes.iter().enumerate() {
                let c = cls.of(Key::Node(bi, n));
                if node.other || matches!(node.src, Src::Opaque | Src::Unknown) {
                    cls.data[c].fixed = true;
                }
                for u in &node.uses {
                    let s = match u {
                        Use::Load { dest, slot } if !b.member.contains_key(dest) => cls.slot(c, *slot),
                        Use::VLoad { dest, tag, slot } if !b.member.contains_key(dest) => cls.vslot(c, tag, *slot),
                        _ => None,
                    };
                    if let Some(s) = s {
                        cls.data[s].fixed = true;
                    }
                }
            }
        }
        let mut memo = HashMap::default();
        let mut busy = HashSet::default();
        let mut lay_of = |k: Key, cls: &mut Classes| -> Option<Rc<Lay>> {
            let c = cls.of(k);
            layout(cls, c, &mut memo, &mut busy)
        };
        let mut lay = Vec::new();
        let mut param_lay = Vec::new();
        let mut ret_lay = Vec::new();
        for (bi, b) in info.iter().enumerate() {
            lay.push((0..b.nodes.len()).map(|n| lay_of(Key::Node(bi, n), &mut cls)).collect::<Vec<_>>());
            param_lay.push(
                (0..b.params.len())
                    .map(|j| match b.params[j] {
                        Some(_) if b.twinnable => lay_of(Key::Param(bi, j), &mut cls),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            );
            ret_lay.push(if b.wide_ret { lay_of(Key::Ret(bi), &mut cls) } else { None });
        }
        // A callee that lets go of a field that may owe a `drop` keeps the
        // object: its caller would hold the word to the end of the call.
        let kept = |l: &Lay, w: Writes| matches!(l.kind, MirAllocKind::Object { type_id, .. } if values.get(&type_id).is_none_or(|c| c.drops & w.stored != 0));
        let param_w = param_lay.iter().zip(&info).map(|(p, b)| p.iter().zip(&b.writes).map(|(l, &w)| l.as_ref().is_some_and(|l| !kept(l, w))).collect()).collect();
        let ret_w = ret_lay.iter().map(Option::is_some).collect();
        let viable = [0, 1].map(|_| lay.iter().map(|w| w.iter().map(Option::is_some).collect()).collect());
        let switch = [0, 1].map(|_| info.iter().map(|b| vec![true; b.calls.len()]).collect());
        Program { bodies, info, values, lay, param_lay, ret_lay, param_w, ret_w, viable, switch }
    }

    fn has_twin(&self, t: usize) -> bool {
        self.ret_w[t] || self.param_w[t].iter().any(|&w| w)
    }

    /// The words body `t`'s twin gives back past its result, those it wrote
    /// of its parameters': the parameter and the index in its words.
    fn outs(&self, t: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        for (j, w) in self.info[t].writes.iter().enumerate() {
            if w.any != 0
                && self.param_w[t][j]
                && let Some(l) = &self.param_lay[t][j]
            {
                for slot in (0..l.slots.len()).filter(|&s| w.any & ValueClass::bit(s) != 0) {
                    out.extend(slot_words(l, slot).map(|k| (j, k)));
                }
            }
        }
        out
    }

    /// Whether body `b`'s twin can give back what it writes of parameter
    /// `j`: every `return` has a result word before those, there is room
    /// for them, and no tail call hands the frame on before they are given
    /// (unless it is the twin's own, passing the same parameters on).
    fn give_ok(&self, b: usize) -> bool {
        let outs = self.outs(b);
        if outs.is_empty() {
            return true;
        }
        let f = &self.bodies[b].mir;
        let result = if self.ret_w[b] { self.ret_lay[b].as_ref().map_or(0, |l| l.words.len()) } else { ret_words(f) };
        let given = self.info[b].rets.iter().all(|&(bi, _)| matches!(f.blocks[bi].term, Some(Terminator::Return { lo: Some(_), .. })));
        result > 0
            && result + outs.len() <= MAX_WORDS
            && given
            && self.info[b].calls.iter().enumerate().all(|(c, call)| !call.tail || self.switch[TWIN][b][c] && call.callee == Some(b) && self.passes_on(b, c))
    }

    /// Tail call `c` of body `b`'s twin to itself gives back the words the
    /// twin does, in the same places.
    fn passes_on(&self, b: usize, c: usize) -> bool {
        let body = &self.info[b];
        let Some((_, gives)) = body.gives.iter().find(|(bi, _)| *bi == body.calls[c].block) else { return false };
        gives.iter().all(|&(j, n)| !self.param_w[b][j] || body.outs.get(&(c, j)) == Some(&n))
    }

    /// Whether a copy of an object of `lay` can mark what its words name
    /// shared, as the runtime's copy does.
    fn can_share(&self, lay: &Lay) -> bool {
        let packs = match lay.kind {
            MirAllocKind::Object { type_id, .. } => self.values.get(&type_id).map_or(u32::MAX, |c| c.packs),
            _ => u32::MAX,
        };
        lay.slots.iter().enumerate().all(|(k, s)| match s {
            Slot::Leaf(at) => lay.words[*at] != MirTy::MaybeObj && (!lay.words[*at].is_heap_word() || packs & ValueClass::bit(k) == 0),
            Slot::Nested { lay, .. } => self.can_share(lay),
        })
    }

    /// Item `slot` of node `n` of body `b` is a tuple nested in its words.
    fn nested(&self, b: usize, n: usize, slot: usize) -> bool {
        self.lay[b][n].as_ref().is_some_and(|l| matches!(l.slots.get(slot), Some(Slot::Nested { .. })))
    }

    /// Payload `slot` of variant `tag` of node `n` of body `b`, an enum, is
    /// nested in its words.
    fn vnested(&self, b: usize, n: usize, tag: &VTag, slot: usize) -> bool {
        self.lay[b][n].as_ref().is_some_and(|l| matches!(vslot_of(l, tag, slot), Some(Slot::Nested { .. })))
    }

    /// Whether node `n` of body `b` keeps no object when `b` runs as `ctx`.
    fn node_ok(&self, b: usize, ctx: usize, n: usize) -> bool {
        let node = &self.info[b].nodes[n];
        let Some(lay) = self.lay[b][n].as_ref() else { return false };
        if node.other || !self.info[b].wanted[n] {
            return false;
        }
        let body = &self.info[b];
        let f = &self.bodies[b].mir;
        let viable = |m: usize| self.viable[ctx][b][m];
        let slot_ok = |s: &Slot, (e, inner): &(ValueId, Option<usize>)| match s {
            Slot::Leaf(at) => fits(lay.words[*at], f.ty(*e)),
            Slot::Nested { .. } => inner.is_some_and(viable),
        };
        let src = match node.src {
            Src::Alloc { ref items, kind, .. } if kind != MirAllocKind::TUPLE && !matches!(kind, MirAllocKind::Object { .. }) => match (kind, lay.variants.as_ref()) {
                (MirAllocKind::Enum { tag }, Some(vs)) => vs.get(&tag).is_some_and(|slots| slots.len() == items.len() && slots.iter().zip(items).all(|(s, e)| slot_ok(s, e))),
                _ => false,
            },
            Src::Alloc { ref items, .. } => lay.variants.is_none() && lay.slots.len() == items.len() && lay.slots.iter().zip(items).all(|(s, e)| slot_ok(s, e)),
            Src::Param(j) => ctx == TWIN && self.param_w[b][j],
            Src::Call(c) => self.switch[ctx][b][c] && body.calls[c].callee.is_some_and(|t| self.ret_w[t]),
            Src::Phi(ref args) => args.iter().all(|&(_, m)| viable(m)),
            Src::Set { parent, slot, value, inner, .. } => viable(parent) && lay.variants.is_none() && lay.slots.get(slot).is_some_and(|s| slot_ok(s, &(value, inner))),
            Src::Renew { parent, slot, .. } => {
                viable(parent)
                    && lay.variants.is_none()
                    && match lay.slots.get(slot) {
                        Some(Slot::Leaf(at)) => lay.words[*at].is_heap_word(),
                        Some(Slot::Nested { .. }) => true,
                        None => false,
                    }
            }
            Src::Out { parent, call, j } => viable(parent) && self.switch[ctx][b][call] && body.calls[call].callee.is_some_and(|t| self.param_w[t].get(j) == Some(&true)),
            Src::Copy { parent, share, .. } => viable(parent) && lay.variants.is_none() && !lay.niche && lay.res.is_none() && (!share || self.can_share(lay)),
            Src::Item { parent, slot } => viable(parent) && self.nested(b, parent, slot),
            Src::None => lay.niche,
            Src::Err { payload } => lay.res.is_some_and(|at| union_word(lay.words[at], f.ty(payload)) == Some(lay.words[at])),
            Src::VItem { parent, ref tag, slot } => viable(parent) && self.vnested(b, parent, tag, slot),
            Src::ErrOf { .. } | Src::Opaque | Src::Unknown => false,
        };
        // An item `slot` read into `dest`.
        let item = |slot: usize, dest: ValueId| match lay.slots.get(slot) {
            Some(Slot::Leaf(at)) => fits(lay.words[*at], f.ty(dest)),
            Some(Slot::Nested { .. }) => body.member.get(&dest).is_some_and(|&m| viable(m)),
            None => false,
        };
        // Payload `slot` of variant `tag` read into `dest`.
        let vitem = |tag: &VTag, slot: usize, dest: ValueId| match vslot_of(lay, tag, slot) {
            Some(Slot::Leaf(at)) => fits(lay.words[*at], f.ty(dest)),
            Some(Slot::Nested { .. }) => body.member.get(&dest).is_some_and(|&m| viable(m)),
            None => false,
        };
        src && node.uses.iter().all(|u| match *u {
            // An enum's words are read by variant, a tuple's by item.
            Use::Load { dest, slot } => lay.variants.is_none() && item(slot, dest),
            Use::VLoad { dest, ref tag, slot } => vitem(tag, slot, dest),
            Use::Match { tag, .. } => lay.variants.as_ref().is_some_and(|vs| vs.contains_key(&tag)),
            Use::Test => lay.niche,
            Use::ErrBit { .. } => lay.res.is_some(),
            Use::ErrPayload { dest } => lay.res.is_some_and(|at| MirCastKind::Word.allows(lay.words[at], f.ty(dest)) || lay.words[at].word_class() == f.ty(dest).word_class()),
            // An `Err`'s payload is a word of its own, not taken apart.
            Use::ErrIn { .. } => false,
            Use::Arg { call, j } => self.switch[ctx][b][call] && body.calls[call].callee.is_some_and(|t| self.param_w[t].get(j) == Some(&true)),
            Use::Ret => ctx == TWIN && self.ret_w[b],
            Use::Phi(p) | Use::Next(p) => viable(p),
            Use::Give => ctx == TWIN,
            Use::Within { parent, slot } => viable(parent) && self.nested(b, parent, slot),
            Use::VWithin { parent, tag, slot } => viable(parent) && self.vnested(b, parent, &VTag::Is(tag), slot),
            Use::Drop { .. } => true,
        })
    }

    /// Whether call `c` of body `b` running as `ctx` can enter its callee's
    /// twin, and gains by it.
    fn call_ok(&self, b: usize, ctx: usize, c: usize) -> bool {
        let call = &self.info[b].calls[c];
        let Some(t) = call.callee else { return false };
        if !self.has_twin(t) || !call.one_word && self.ret_w[t] {
            return false;
        }
        let body = &self.info[b];
        let mut gain = false;
        for (j, &w) in self.param_w[t].iter().enumerate() {
            if !w {
                continue;
            }
            let Some(&Some(n)) = call.nodes.get(j) else { return false };
            if !self.viable[ctx][b][n] {
                return false;
            }
            gain = true;
        }
        if call.args.len() != self.param_w[t].len() {
            return false;
        }
        // Written words come back after the result, so a tail call stays one
        // only in the twin itself.
        if call.tail && !self.outs(t).is_empty() && !(ctx == TWIN && t == b && self.passes_on(b, c)) {
            return false;
        }
        if !self.ret_w[t] && call.words != ret_words(&self.bodies[t].mir) && !self.outs(t).is_empty() {
            return false;
        }
        if self.ret_w[t] {
            let dest = body.member.get(&call.dest).copied();
            let kept = dest.is_none_or(|n| !self.viable[ctx][b][n]);
            if kept {
                // A caller that keeps the object builds it again from the
                // words, past the call; an `Option` would need a branch.
                if !self.ret_lay[t].as_ref().is_some_and(|l| l.rebuild) {
                    return false;
                }
            } else {
                gain = true;
            }
        }
        gain
    }

    fn ret_ok(&self, b: usize) -> bool {
        let info = &self.info[b];
        let niche = self.ret_lay[b].as_ref().is_some_and(|l| l.niche);
        !info.rets.is_empty()
            && info.rets.iter().any(|(_, r)| matches!(r, RetSite::Node(_)))
            && info.rets.iter().all(|&(_, r)| match r {
                RetSite::Node(n) => self.viable[TWIN][b][n],
                RetSite::None => niche,
                RetSite::Other => false,
            })
    }

    fn solve(&mut self) {
        loop {
            let mut changed = false;
            for b in 0..self.info.len() {
                for ctx in [ORIG, TWIN] {
                    if ctx == TWIN && !self.info[b].twinnable {
                        continue;
                    }
                    for n in 0..self.info[b].nodes.len() {
                        if self.viable[ctx][b][n] && !self.node_ok(b, ctx, n) {
                            self.viable[ctx][b][n] = false;
                            changed = true;
                        }
                    }
                    for c in 0..self.info[b].calls.len() {
                        if self.switch[ctx][b][c] && !self.call_ok(b, ctx, c) {
                            self.switch[ctx][b][c] = false;
                            changed = true;
                        }
                    }
                }
                for j in 0..self.param_w[b].len() {
                    if self.param_w[b][j] && !self.info[b].params[j].is_some_and(|n| self.viable[TWIN][b][n]) {
                        self.param_w[b][j] = false;
                        changed = true;
                    }
                }
                if self.ret_w[b] && !self.ret_ok(b) {
                    self.ret_w[b] = false;
                    changed = true;
                }
                // One written parameter less at a time.
                while !self.give_ok(b) {
                    let (j, _) = *self.outs(b).last().expect("a written word");
                    self.param_w[b][j] = false;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// The twins some running body calls: the bodies' own switched calls,
    /// then those of the twins they reach.
    fn twins(&self) -> Vec<usize> {
        let mut need: Vec<usize> = Vec::new();
        let mut seen: HashSet<usize> = HashSet::default();
        let mut work: Vec<(usize, usize)> = (0..self.info.len()).map(|b| (b, ORIG)).collect();
        while let Some((b, ctx)) = work.pop() {
            for (c, call) in self.info[b].calls.iter().enumerate() {
                if self.switch[ctx][b][c]
                    && let Some(t) = call.callee
                    && seen.insert(t)
                {
                    need.push(t);
                    work.push((t, TWIN));
                }
            }
        }
        need.sort_unstable();
        need
    }

    /// Whether body `b` running as `ctx` takes any node apart.
    fn changes(&self, b: usize, ctx: usize) -> bool {
        self.switch[ctx][b].iter().any(|&s| s) || self.viable[ctx][b].iter().any(|&v| v)
    }

    /// Body `b` running as `ctx`, rewritten: its dissolved nodes' objects
    /// gone, its switched calls entering twins (`twin_of`).
    fn rewrite(&self, b: usize, ctx: usize, twin_of: &HashMap<usize, Label>) -> (MirFunc, usize) {
        let mut f = self.bodies[b].mir.clone();
        let info = &self.info[b];
        let viable = &self.viable[ctx][b];
        // Constants a rewrite adds: in place of a dissolved tuple, and at
        // the end of a block.
        let mut at: HashMap<ValueId, Vec<MirInst>> = HashMap::default();
        let mut tail: HashMap<usize, Vec<MirInst>> = HashMap::default();
        // Each dissolved node's words.
        let mut node_words: HashMap<usize, Vec<ValueId>> = HashMap::default();
        let mut gone: HashSet<ValueId> = HashSet::default();
        let mut subst: HashMap<ValueId, ValueId> = HashMap::default();
        let lay = |n: usize| self.lay[b][n].clone().expect("a dissolved node's words");
        if ctx == TWIN {
            let mut params = Vec::new();
            for (j, &p) in f.params.clone().iter().enumerate() {
                if self.param_w[b][j] {
                    let tys = self.param_lay[b][j].clone().expect("a parameter's words").words.clone();
                    let ws: Vec<ValueId> = tys.iter().map(|&t| new_value(&mut f, t)).collect();
                    params.extend(ws.iter().copied());
                    node_words.insert(info.params[j].expect("a parameter's node"), ws);
                } else {
                    params.push(p);
                }
            }
            f.params = params;
        }
        // Switched calls: their result words.
        let mut call_words: HashMap<usize, Vec<ValueId>> = HashMap::default();
        for (c, call) in info.calls.iter().enumerate() {
            if !self.switch[ctx][b][c] {
                continue;
            }
            let t = call.callee.expect("a switched call's callee");
            if self.ret_w[t] {
                let tys = self.ret_lay[t].clone().expect("a result's words").words.clone();
                let dissolved = info.member.get(&call.dest).copied().filter(|&n| viable[n]);
                // A dissolved result's first word keeps the result's name;
                // a kept one names the object rebuilt after the call.
                let mut ws: Vec<ValueId> = Vec::with_capacity(tys.len());
                for (k, &ty) in tys.iter().enumerate() {
                    if k == 0 && dissolved.is_some() {
                        f.types[call.dest.index()] = ty;
                        ws.push(call.dest);
                    } else {
                        ws.push(new_value(&mut f, ty));
                    }
                }
                if let Some(n) = dissolved {
                    node_words.insert(n, ws.clone());
                }
                call_words.insert(c, ws);
            }
        }
        // The words those calls wrote of their arguments, by call and place.
        let mut out_words: HashMap<usize, OutWords> = HashMap::default();
        for (c, call) in info.calls.iter().enumerate() {
            if self.switch[ctx][b][c] {
                let t = call.callee.expect("a switched call's callee");
                let ws = self.outs(t).into_iter().map(|(j, k)| ((j, k), new_value(&mut f, self.param_lay[t][j].as_ref().expect("a parameter's words").words[k]))).collect();
                out_words.insert(c, ws);
            }
        }
        // A dissolved φ's words are φs of its incoming nodes' words; a
        // `None`'s are zeros and a `false` flag.
        for (n, node) in info.nodes.iter().enumerate() {
            if !viable[n] {
                continue;
            }
            match node.src {
                Src::Phi(_) => {
                    let ws = lay(n).words.iter().map(|&t| new_value(&mut f, t)).collect();
                    node_words.insert(n, ws);
                }
                Src::None => {
                    let mut ws = Vec::new();
                    for &t in &lay(n).words {
                        ws.push(zero(&mut f, t, at.entry(node.members[0]).or_default()));
                    }
                    node_words.insert(n, ws);
                }
                // An `Err`: its payload in the word it shares, zeros in the
                // `Ok`'s others, a `false` flag.
                Src::Err { payload } => {
                    let l = lay(n);
                    let share = l.res.expect("a Result's shared word");
                    let mut out = Vec::new();
                    let mut ws = Vec::new();
                    for (k, &t) in l.words.iter().enumerate() {
                        if k == share {
                            ws.push(as_word(&mut f, payload, t, &mut out));
                        } else {
                            ws.push(zero(&mut f, t, &mut out));
                        }
                    }
                    at.entry(node.members[0]).or_default().extend(out);
                    node_words.insert(n, ws);
                }
                _ => {}
            }
        }
        // Fresh tuples (their nested items' words first) and item loads
        // (their parents' words first), to a fixed point.
        loop {
            let mut grew = false;
            for (n, node) in info.nodes.iter().enumerate() {
                if !viable[n] || node_words.contains_key(&n) {
                    continue;
                }
                let l = lay(n);
                let ws = match &node.src {
                    // A variant: its payload's words where it puts them,
                    // zeros in the rest, its tag last.
                    Src::Alloc { items, kind: MirAllocKind::Enum { tag }, anchor, .. } if l.variants.is_some() => {
                        let slots = &l.variants.as_ref().expect("an enum's variants")[tag];
                        let mut out = Vec::new();
                        let mut ws: Vec<Option<ValueId>> = vec![None; l.words.len()];
                        let mut ready = true;
                        for (s, (e, m)) in slots.iter().zip(items) {
                            match s {
                                Slot::Leaf(k) => ws[*k] = Some(as_word(&mut f, *e, l.words[*k], &mut out)),
                                Slot::Nested { at: off, .. } => match m.and_then(|m| node_words.get(&m)) {
                                    Some(inner) => {
                                        for (k, &w) in inner.iter().enumerate() {
                                            ws[off + k] = Some(w);
                                        }
                                    }
                                    None => ready = false,
                                },
                            }
                        }
                        if !ready {
                            continue;
                        }
                        let last = l.words.len() - 1;
                        let ws: Vec<ValueId> = ws
                            .into_iter()
                            .enumerate()
                            .map(|(k, w)| match w {
                                Some(w) => w,
                                None if k == last => {
                                    let z = new_value(&mut f, MirTy::I64);
                                    out.push(MirInst::Const { dest: z, c: MirConst::I64(i64::from(*tag)) });
                                    z
                                }
                                None => zero(&mut f, l.words[k], &mut out),
                            })
                            .collect();
                        at.entry(*anchor).or_default().extend(out);
                        ws
                    }
                    // Field `slot`'s new word, the others as they were. The
                    // old one is held to the store, as the object held it.
                    Src::Set { parent, slot, value, inner, dest } => {
                        let Some(mut ws) = node_words.get(parent).cloned() else { continue };
                        let mut out = Vec::new();
                        let r = slot_words(&l, *slot);
                        let new = match &l.slots[*slot] {
                            Slot::Leaf(k) => vec![as_word(&mut f, *value, l.words[*k], &mut out)],
                            Slot::Nested { .. } => match inner.and_then(|m| node_words.get(&m)) {
                                Some(inner) => inner.clone(),
                                None => continue,
                            },
                        };
                        for k in r.clone().filter(|&k| l.words[k].is_heap_word() || l.words[k] == MirTy::MaybeObj) {
                            let t = new_value(&mut f, MirTy::Bool);
                            out.push(MirInst::KeepAlive { dest: t, value: ws[k] });
                        }
                        ws.splice(r, new);
                        at.entry(*dest).or_default().extend(out);
                        ws
                    }
                    // A field's word made unique on its own; a nested
                    // object's words are nobody else's.
                    Src::Renew { parent, slot, dest } => {
                        let Some(mut ws) = node_words.get(parent).cloned() else { continue };
                        if let Slot::Leaf(k) = l.slots[*slot] {
                            let out = at.entry(*dest).or_default();
                            ws[k] = cow_word(&mut f, ws[k], true, out);
                        }
                        ws
                    }
                    Src::Out { parent, call, j } => {
                        let Some(mut ws) = node_words.get(parent).cloned() else { continue };
                        for &((oj, k), w) in &out_words[call] {
                            if oj == *j {
                                ws[k] = w;
                            }
                        }
                        ws
                    }
                    // The copy's words are the source's, each with one more
                    // name when the source goes on.
                    Src::Copy { parent, dest, share } => {
                        let Some(mut ws) = node_words.get(parent).cloned() else { continue };
                        if *share {
                            let out = at.entry(*dest).or_default();
                            for k in (0..ws.len()).filter(|&k| l.words[k].is_heap_word()) {
                                ws[k] = cow_word(&mut f, ws[k], false, out);
                            }
                        }
                        ws
                    }
                    Src::Alloc { items, anchor, .. } => {
                        let mut ws = Vec::with_capacity(l.words.len());
                        let mut ready = true;
                        let mut casts = Vec::new();
                        for (s, (e, m)) in l.slots.iter().zip(items) {
                            match s {
                                Slot::Leaf(k) => ws.push(as_word(&mut f, *e, l.words[*k], &mut casts)),
                                Slot::Nested { .. } => match m.and_then(|m| node_words.get(&m)) {
                                    Some(inner) => ws.extend(inner.iter().copied()),
                                    None => ready = false,
                                },
                            }
                        }
                        if !ready {
                            continue;
                        }
                        at.entry(*anchor).or_default().extend(casts);
                        if l.niche || l.res.is_some() {
                            // `Some`'s (`Ok`'s) flag: where the tuple was
                            // made, or, read by nothing but one return, at
                            // the end of its block.
                            let t = new_value(&mut f, MirTy::Bool);
                            let flag = MirInst::Const { dest: t, c: MirConst::Bool(true) };
                            let mut rets = info.rets.iter().filter(|(_, r)| matches!(r, RetSite::Node(m) if *m == n)).map(|(bi, _)| *bi);
                            let unread = node.uses.iter().all(|u| matches!(u, Use::Ret | Use::Load { .. } | Use::ErrPayload { .. } | Use::Drop { .. }));
                            match (rets.next(), rets.next()) {
                                (Some(bi), None) if unread => tail.entry(bi).or_default().push(flag),
                                _ => at.entry(*anchor).or_default().push(flag),
                            }
                            ws.push(t);
                        }
                        ws
                    }
                    Src::VItem { parent, tag, slot } => {
                        let Some(pw) = node_words.get(parent) else { continue };
                        let Some(Slot::Nested { at: off, lay: inner }) = vslot_of(&lay(*parent), tag, *slot).cloned() else {
                            unreachable!("a dissolved payload is nested in its enum's words")
                        };
                        pw[off..off + inner.words.len()].to_vec()
                    }
                    Src::Item { .. } => {
                        let (parent, slot) = node.src.item().expect("an item");
                        let Some(pw) = node_words.get(&parent) else { continue };
                        let Some(Slot::Nested { at: off, lay: inner }) = lay(parent).slots.get(slot).cloned() else {
                            unreachable!("a dissolved item is nested in its parent's words")
                        };
                        pw[off..off + inner.words.len()].to_vec()
                    }
                    _ => unreachable!("words of a dissolved node"),
                };
                node_words.insert(n, ws);
                grew = true;
            }
            if !grew {
                break;
            }
        }
        for (n, node) in info.nodes.iter().enumerate() {
            if !viable[n] {
                continue;
            }
            gone.extend(node.members.iter().copied());
            if let Src::Set { dest, .. } = node.src {
                gone.insert(dest);
            }
            gone.extend(info.inits.get(&n).into_iter().flatten().copied());
            let l = lay(n);
            for u in &node.uses {
                match *u {
                    Use::Load { .. } | Use::VLoad { .. } => {
                        let (dest, s) = match u {
                            Use::Load { dest, slot } => (*dest, &l.slots[*slot]),
                            Use::VLoad { dest, tag, slot } => (*dest, vslot_of(&l, tag, *slot).expect("a variant's payload")),
                            _ => unreachable!("an item read"),
                        };
                        if let Slot::Leaf(i) = *s {
                            let w = node_words[&n][i];
                            let to = f.ty(dest);
                            if f.ty(w).word_class() == to.word_class() {
                                subst.insert(dest, w);
                            } else {
                                at.entry(dest).or_default().push(MirInst::Cast { dest, kind: MirCastKind::Word, to, src: w });
                            }
                        }
                        gone.insert(dest);
                    }
                    // Whether it is an `Err`: its flag's `not`, as the `int`
                    // the test reads.
                    Use::ErrBit { dest } => {
                        let flag = *node_words[&n].last().expect("a Result's flag");
                        let not = new_value(&mut f, MirTy::Bool);
                        let to = f.ty(dest);
                        let c = at.entry(dest).or_default();
                        c.push(MirInst::Unary { op: MirUnaryOp::Not, dest: not, src: flag });
                        c.push(MirInst::Cast { dest, kind: MirCastKind::Word, to, src: not });
                        gone.insert(dest);
                    }
                    Use::ErrPayload { dest } => {
                        let w = node_words[&n][l.res.expect("a Result's shared word")];
                        let to = f.ty(dest);
                        if f.ty(w) == to {
                            subst.insert(dest, w);
                        } else {
                            at.entry(dest).or_default().push(MirInst::Cast { dest, kind: MirCastKind::Word, to, src: w });
                        }
                        gone.insert(dest);
                    }
                    // A match on the variant: a branch on its tag word.
                    Use::Match { block, tag } => {
                        let word = *node_words[&n].last().expect("an enum's tag word");
                        let Some(Terminator::JumpIfMatch { taken, not_taken, .. }) = f.blocks[block].term else { unreachable!("a match's terminator") };
                        let k = new_value(&mut f, MirTy::I64);
                        let cond = new_value(&mut f, MirTy::Bool);
                        let c = tail.entry(block).or_default();
                        c.push(MirInst::Const { dest: k, c: MirConst::I64(i64::from(tag)) });
                        c.push(MirInst::Cmp { dest: cond, op: MirCmpOp::Eq, ty: MirTy::I64, lhs: word, rhs: k });
                        f.blocks[block].term = Some(Terminator::Br { cond, taken, not_taken });
                    }
                    Use::Drop { dest, keep } => {
                        gone.insert(dest);
                        if keep {
                            for (k, &w) in node_words[&n].iter().enumerate() {
                                if l.words[k].is_heap_word() || l.words[k] == MirTy::MaybeObj {
                                    let t = new_value(&mut f, MirTy::Bool);
                                    at.entry(dest).or_default().push(MirInst::KeepAlive { dest: t, value: w });
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        // An `int` word here is a number (one that may name an object is a
        // maybe-object word, [`item_ty`]), so nothing counts it.
        let rebuilt = call_words.iter().filter_map(|(&c, ws)| Some((self.ret_lay[info.calls[c].callee?].clone()?, ws)));
        for (l, ws) in node_words.iter().map(|(&n, ws)| (lay(n), ws)).chain(rebuilt) {
            for (&w, &t) in ws.iter().zip(&l.words) {
                if t == MirTy::I64 && f.ty(w) == MirTy::I64 {
                    f.scalar_words.insert(w);
                }
            }
        }
        // The φs of written objects go at their blocks' starts.
        let mut heads: HashMap<usize, Vec<MirInst>> = HashMap::default();
        for (n, node) in info.nodes.iter().enumerate() {
            if viable[n]
                && let Src::Phi(args) = &node.src
            {
                let tys = lay(n).words.clone();
                let phis = (0..tys.len())
                    .map(|k| MirInst::Phi { dest: node_words[&n][k], ty: tys[k], args: args.iter().map(|&(blk, a)| (blk, node_words[&a][k])).collect() })
                    .collect::<Vec<_>>();
                match node.members.first() {
                    Some(&d) => at.entry(d).or_default().extend(phis),
                    None => {
                        let (_, block) = *info.phis.iter().find(|(m, _)| *m == n).expect("a written object's φ");
                        heads.entry(block).or_default().extend(phis);
                    }
                }
            }
        }
        let flag_of = |test: ValueId| -> Option<ValueId> {
            let n = *info.tests.get(&test)?;
            viable[n].then(|| *node_words[&n].last().expect("words"))
        };
        let mut moved = 0;
        let call_index: HashMap<ValueId, usize> = info.calls.iter().enumerate().map(|(c, call)| (call.dest, c)).collect();
        for bi in 0..f.blocks.len() {
            let insts = std::mem::take(&mut f.blocks[bi].insts);
            let mut out = heads.remove(&bi).unwrap_or_default();
            for mut inst in insts {
                if let MirInst::Unary { op: MirUnaryOp::Not, dest, src } = &mut inst
                    && let Some(flag) = flag_of(*dest)
                {
                    *src = flag;
                }
                let mut rebuild = Vec::new();
                if let MirInst::Call { dest, dest_hi, dest_more, target, args } = &mut inst
                    && let Some(&c) = call_index.get(dest)
                    && self.switch[ctx][b][c]
                {
                    let t = info.calls[c].callee.expect("callee");
                    let mut out_args = Vec::new();
                    for (j, a) in args.iter().enumerate() {
                        if self.param_w[t][j] {
                            out_args.extend(node_words[&info.calls[c].nodes[j].expect("an argument's node")].iter().copied());
                        } else {
                            out_args.push(*a);
                        }
                    }
                    *args = out_args;
                    let label = twin_of[&t];
                    if f.tail_targets.contains(target) {
                        f.tail_targets.insert(label);
                    }
                    *target = label;
                    if let Some(ws) = call_words.get(&c) {
                        let old = *dest;
                        *dest = ws[0];
                        *dest_hi = ws.get(1).copied();
                        *dest_more = ws.get(2..).unwrap_or_default().to_vec();
                        if old != ws[0]
                            && let Some(loc) = f.value_locs.get(&old).copied()
                        {
                            f.value_locs.insert(ws[0], loc);
                        }
                        if old != ws[0] && f.steady_calls.remove(&old) {
                            f.steady_calls.insert(ws[0]);
                        }
                        if !info.member.get(&old).is_some_and(|&n| viable[n]) {
                            // The caller keeps the object: build it here.
                            let l = self.ret_lay[t].clone().expect("a result's words");
                            build(&mut f, &l, ws, Some(old), &mut rebuild);
                        }
                    }
                    // What it wrote of its arguments' words, after its result.
                    let outs = &out_words[&c];
                    if !outs.is_empty() {
                        for &(_, w) in outs {
                            if dest_hi.is_none() {
                                *dest_hi = Some(w);
                            } else {
                                dest_more.push(w);
                            }
                        }
                        f.pure_calls.remove(dest);
                    }
                    moved += 1;
                }
                let d = inst.dest();
                if !gone.contains(&d) || matches!(inst, MirInst::Call { .. }) {
                    out.push(inst);
                } else if let Some(c) = at.remove(&d) {
                    out.extend(c);
                }
                out.extend(rebuild);
            }
            f.blocks[bi].insts = out;
        }
        // Returns of words.
        if ctx == TWIN && self.ret_w[b] {
            let tys = self.ret_lay[b].clone().expect("a result's words").words.clone();
            for &(bi, site) in &info.rets {
                let ws: Vec<ValueId> = match site {
                    RetSite::Node(n) => node_words[&n].clone(),
                    RetSite::None => tys
                        .iter()
                        .map(|&ty| zero(&mut f, ty, tail.entry(bi).or_default()))
                        .collect(),
                    RetSite::Other => unreachable!("a twin returns words from every return"),
                };
                f.blocks[bi].term = Some(Terminator::Return { lo: Some(ws[0]), hi: ws.get(1).copied(), more: ws.get(2..).unwrap_or_default().to_vec() });
            }
            f.ret_ty = Some(tys[0]);
            f.ret_hi_ty = tys.get(1).copied();
            f.ret_more_tys = tys.get(2..).unwrap_or_default().to_vec();
            f.ret_layout = if tys.len() > 1 { crate::layout::MirLayout::TwoSlot } else { crate::layout::MirLayout::Word };
        }
        // Then what the twin wrote of its parameters' words.
        let outs = if ctx == TWIN { self.outs(b) } else { Vec::new() };
        if !outs.is_empty() {
            for (bi, gives) in &info.gives {
                let ws: Vec<ValueId> = outs.iter().map(|&(j, k)| node_words[&gives.iter().find(|(g, _)| *g == j).expect("a written parameter").1][k]).collect();
                let Some(Terminator::Return { hi, more, .. }) = &mut f.blocks[*bi].term else { unreachable!("a return") };
                for w in ws {
                    if hi.is_none() {
                        *hi = Some(w);
                    } else {
                        more.push(w);
                    }
                }
            }
            for &(j, k) in &outs {
                let ty = self.param_lay[b][j].as_ref().expect("a parameter's words").words[k];
                if f.ret_hi_ty.is_none() {
                    f.ret_hi_ty = Some(ty);
                } else {
                    f.ret_more_tys.push(ty);
                }
            }
            f.ret_layout = crate::layout::MirLayout::TwoSlot;
        }
        for (bi, consts) in tail {
            f.blocks[bi].insts.extend(consts);
        }
        f.replace_uses(&subst);
        f.bound_words.retain(|v| !gone.contains(v));
        f.local_binds.retain(|(_, v)| !gone.contains(v));
        f.debug_slots.retain(|_, v| !gone.contains(v));
        dce(&mut f);
        (f, moved)
    }
}

/// Give each body a `$words` twin when a direct call can use it, and point
/// those calls at it; take apart the tuples a body's φs carry. Returns how
/// many calls moved.
pub fn wide_call_twins(bodies: &mut Vec<NativeBody>) -> usize {
    let mut prog = Program::new(bodies);
    if !(0..prog.info.len()).any(|b| prog.has_twin(b) || prog.viable[ORIG][b].iter().any(|&v| v)) {
        return 0;
    }
    prog.solve();
    let need = prog.twins();
    let first = bodies.iter().flat_map(|b| b.entry.into_iter().chain(b.mir.code_targets())).map(|l| l.0).max().unwrap_or(0) + 1;
    let twin_of: HashMap<usize, Label> = need.iter().zip(first..).map(|(&t, l)| (t, Label(l))).collect();
    let mut moved = 0;
    let mut rewritten: Vec<(usize, MirFunc)> = Vec::new();
    for b in 0..bodies.len() {
        if prog.changes(b, ORIG) {
            let (f, n) = prog.rewrite(b, ORIG, &twin_of);
            moved += n;
            rewritten.push((b, f));
        }
    }
    let mut twins = Vec::new();
    for &t in &need {
        let (mut f, n) = prog.rewrite(t, TWIN, &twin_of);
        moved += n;
        let name = format!("{}{}", bodies[t].name, common::WORDS_TWIN_SUFFIX);
        f.name = name.clone();
        // Only direct calls reach a twin: no function value's entry.
        f.pair_twin = None;
        twins.push(NativeBody { name, entry: Some(twin_of[&t]), mir: f });
    }
    drop(prog);
    for (_, f) in &rewritten {
        super::specialize::check_after(f, "wide_call_twins");
    }
    for (b, f) in rewritten {
        bodies[b].mir = f;
    }
    let labels: HashSet<Label> = twins.iter().filter_map(|t| t.entry).collect();
    bodies.extend(twins);
    drop_unread_words(bodies, &labels);
    for b in bodies.iter().filter(|b| b.entry.is_some_and(|l| labels.contains(&l))) {
        super::specialize::check_after(&b.mir, "wide_call_twins");
    }
    moved
}

/// Drop the parameters of the bodies at `twins` that nothing reads, and
/// the arguments for them: a field the function does not name, or only
/// hands on to a call that does not either. Only direct calls reach those
/// bodies.
fn drop_unread_words(bodies: &mut [NativeBody], twins: &HashSet<Label>) {
    let at: HashMap<Label, usize> = bodies.iter().enumerate().filter_map(|(i, b)| Some((b.entry.filter(|l| twins.contains(l))?, i))).collect();
    // Each parameter: read, or handed on as `(twin, parameter)`.
    let mut read: HashSet<(usize, usize)> = HashSet::default();
    let mut handed: HashMap<(usize, usize), Vec<(usize, usize)>> = HashMap::default();
    let mut work = Vec::new();
    for (&label, &b) in &at {
        let f = &bodies[b].mir;
        debug_assert_eq!(f.name, bodies[b].name, "{label:?}");
        let index: HashMap<ValueId, usize> = f.params.iter().enumerate().map(|(j, &p)| (p, j)).collect();
        let mut hit = |v: ValueId, work: &mut Vec<(usize, usize)>| {
            if let Some(&j) = index.get(&v)
                && read.insert((b, j))
            {
                work.push((b, j));
            }
        };
        for block in &f.blocks {
            for i in &block.insts {
                match i {
                    MirInst::Call { target, args, .. } if at.contains_key(target) => {
                        for (k, a) in args.iter().enumerate() {
                            if let Some(&j) = index.get(a) {
                                handed.entry((at[target], k)).or_default().push((b, j));
                            }
                        }
                    }
                    _ => i.operands().into_iter().for_each(|v| hit(v, &mut work)),
                }
            }
            block.term.iter().flat_map(|t| t.uses()).for_each(|v| hit(v, &mut work));
        }
    }
    while let Some(p) = work.pop() {
        for &q in handed.get(&p).into_iter().flatten() {
            if read.insert(q) {
                work.push(q);
            }
        }
    }
    let unread: HashMap<Label, Vec<bool>> = at
        .iter()
        .map(|(&l, &b)| (l, (0..bodies[b].mir.params.len()).map(|j| !read.contains(&(b, j))).collect::<Vec<_>>()))
        .filter(|(_, u)| u.contains(&true))
        .collect();
    if unread.is_empty() {
        return;
    }
    for b in bodies.iter_mut() {
        let mut less = false;
        for i in b.mir.blocks.iter_mut().flat_map(|b| &mut b.insts) {
            if let MirInst::Call { target, args, .. } = i
                && let Some(u) = unread.get(target)
            {
                let mut k = 0;
                args.retain(|_| {
                    k += 1;
                    !u[k - 1]
                });
                less = true;
            }
        }
        if let Some(u) = b.entry.and_then(|l| unread.get(&l)) {
            let mut k = 0;
            b.mir.params.retain(|_| {
                k += 1;
                !u[k - 1]
            });
        }
        if less {
            dce(&mut b.mir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::CallAbi;
    use crate::mir::builder::MirBuilder;

    fn scalar3() -> common::PackedKinds {
        (0..3).fold(0, |k, i| k | (common::PackedKinds::from(common::WORD_SCALAR) << (2 * i)))
    }

    /// `sum3(t) = t.0 + t.1 + t.2` at label 1.
    fn sum3() -> NativeBody {
        let mut b = MirBuilder::new("sum3");
        let t = b.add_param(MirTy::HeapRef).unwrap();
        let x = b.ins_product_load(t, 0, MirTy::I64).unwrap();
        let y = b.ins_product_load(t, 1, MirTy::I64).unwrap();
        let z = b.ins_product_load(t, 2, MirTy::I64).unwrap();
        let s = b.ins_binop(crate::mir::MirBinOp::Add, x, y).unwrap();
        let s = b.ins_binop(crate::mir::MirBinOp::Add, s, z).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(s)).unwrap();
        NativeBody { name: "sum3".into(), entry: Some(Label(1)), mir: b.finish().unwrap() }
    }

    /// `make3(a) = (a, a, a)` at label 2.
    fn make3() -> NativeBody {
        let mut b = MirBuilder::new("make3");
        let a = b.add_param(MirTy::I64).unwrap();
        let t = b.ins_alloc_kinds(MirAllocKind::TUPLE, vec![a, a, a], scalar3()).unwrap();
        b.set_ret_ty(MirTy::HeapRef);
        b.ret(Some(t)).unwrap();
        NativeBody { name: "make3".into(), entry: Some(Label(2)), mir: b.finish().unwrap() }
    }

    fn word_abi(params: usize, ret: MirTy) -> CallAbi {
        CallAbi { params: vec![MirTy::HeapRef; params], ret, ret_hi: None }
    }

    fn allocs(f: &MirFunc) -> usize {
        f.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i, MirInst::Alloc { .. })).count()
    }

    fn calls(f: &MirFunc) -> Vec<(Label, usize)> {
        f.blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|i| match i {
                MirInst::Call { target, args, .. } => Some((*target, args.len())),
                _ => None,
            })
            .collect()
    }

    fn twin(bodies: &[NativeBody], name: &str) -> Label {
        bodies.iter().find(|b| b.name == name).and_then(|b| b.entry).expect("a twin")
    }

    #[test]
    fn a_fresh_tuple_argument_goes_as_its_words() {
        let mut b = MirBuilder::new("main");
        let a = b.add_param(MirTy::I64).unwrap();
        let t = b.ins_alloc_kinds(MirAllocKind::TUPLE, vec![a, a, a], scalar3()).unwrap();
        let (r, _) = b.ins_call(Label(1), vec![t], &word_abi(1, MirTy::I64)).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(r)).unwrap();
        let mut bodies = vec![sum3(), NativeBody { name: "main".into(), entry: Some(Label(3)), mir: b.finish().unwrap() }];
        assert_eq!(wide_call_twins(&mut bodies), 1);
        let sum = twin(&bodies, "sum3$words");
        assert_eq!(bodies.iter().find(|b| b.entry == Some(sum)).unwrap().mir.params.len(), 3);
        let main = &bodies[1].mir;
        assert_eq!(allocs(main), 0);
        assert_eq!(calls(main), vec![(sum, 3)]);
    }

    #[test]
    fn a_result_passed_on_goes_as_its_words_and_a_kept_one_stays() {
        // main(a) { k = make3(a); sum3(make3(a)); return k }
        let mut b = MirBuilder::new("main");
        let a = b.add_param(MirTy::I64).unwrap();
        let (k, _) = b.ins_call(Label(2), vec![a], &word_abi(1, MirTy::HeapRef)).unwrap();
        let (t, _) = b.ins_call(Label(2), vec![a], &word_abi(1, MirTy::HeapRef)).unwrap();
        let _ = b.ins_call(Label(1), vec![t], &word_abi(1, MirTy::I64)).unwrap();
        b.set_ret_ty(MirTy::HeapRef);
        b.ret(Some(k)).unwrap();
        let mut bodies = vec![sum3(), make3(), NativeBody { name: "main".into(), entry: Some(Label(3)), mir: b.finish().unwrap() }];
        assert_eq!(wide_call_twins(&mut bodies), 2);
        let (make, sum) = (twin(&bodies, "make3$words"), twin(&bodies, "sum3$words"));
        // `main` has no twin, so the result it returns stays the object
        // `make3` builds; the one it passes on is never built.
        let main = &bodies[2].mir;
        assert_eq!(calls(main), vec![(Label(2), 1), (make, 1), (sum, 3)]);
        assert_eq!(allocs(main), 0);
    }
    fn kinds(ks: &[u8]) -> common::PackedKinds {
        common::pack_word_kinds(ks.iter().copied())
    }

    fn main_of(mut b: MirBuilder, r: ValueId) -> NativeBody {
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(r)).unwrap();
        NativeBody { name: "main".into(), entry: Some(Label(9)), mir: b.finish().unwrap() }
    }

    fn params_of(bodies: &[NativeBody], name: &str) -> usize {
        bodies.iter().find(|b| b.name == name).expect("a twin").mir.params.len()
    }

    #[test]
    fn a_nested_tuple_argument_goes_as_its_leaf_words() {
        // weigh(t) = t.0.0 + t.0.1 + t.1, called with ((a, a), a).
        let mut b = MirBuilder::new("weigh");
        let t = b.add_param(MirTy::HeapRef).unwrap();
        let p = b.ins_product_load(t, 0, MirTy::HeapRef).unwrap();
        let x = b.ins_product_load(p, 0, MirTy::I64).unwrap();
        let y = b.ins_product_load(p, 1, MirTy::I64).unwrap();
        let z = b.ins_product_load(t, 1, MirTy::I64).unwrap();
        let s = b.ins_binop(crate::mir::MirBinOp::Add, x, y).unwrap();
        let s = b.ins_binop(crate::mir::MirBinOp::Add, s, z).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(s)).unwrap();
        let weigh = NativeBody { name: "weigh".into(), entry: Some(Label(1)), mir: b.finish().unwrap() };
        let mut m = MirBuilder::new("main");
        let a = m.add_param(MirTy::I64).unwrap();
        let inner = m.ins_alloc_kinds(MirAllocKind::TUPLE, vec![a, a], kinds(&[common::WORD_SCALAR; 2])).unwrap();
        let outer = m.ins_alloc_kinds(MirAllocKind::TUPLE, vec![inner, a], kinds(&[common::WORD_POINTER, common::WORD_SCALAR])).unwrap();
        let (r, _) = m.ins_call(Label(1), vec![outer], &word_abi(1, MirTy::I64)).unwrap();
        let mut bodies = vec![weigh, main_of(m, r)];
        assert_eq!(wide_call_twins(&mut bodies), 1);
        assert_eq!(params_of(&bodies, "weigh$words"), 3);
        assert_eq!(allocs(&bodies[1].mir), 0);
        assert_eq!(allocs(&bodies.iter().find(|b| b.name == "weigh$words").unwrap().mir), 0);
    }

    #[test]
    fn a_heap_item_goes_as_a_word_beside_the_numbers() {
        // len3(t) = len(t.0) + t.1 + t.2, called with (s, a, a).
        let mut b = MirBuilder::new("len3");
        let t = b.add_param(MirTy::HeapRef).unwrap();
        let s = b.ins_product_load(t, 0, MirTy::HeapRef).unwrap();
        let n = b.ins_array_len(s).unwrap();
        let y = b.ins_product_load(t, 1, MirTy::I64).unwrap();
        let z = b.ins_product_load(t, 2, MirTy::I64).unwrap();
        let r = b.ins_binop(crate::mir::MirBinOp::Add, n, y).unwrap();
        let r = b.ins_binop(crate::mir::MirBinOp::Add, r, z).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(r)).unwrap();
        let len3 = NativeBody { name: "len3".into(), entry: Some(Label(1)), mir: b.finish().unwrap() };
        let mut m = MirBuilder::new("main");
        let a = m.add_param(MirTy::I64).unwrap();
        let s = m.add_param(MirTy::HeapRef).unwrap();
        let k = kinds(&[common::WORD_POINTER, common::WORD_SCALAR, common::WORD_SCALAR]);
        let tup = m.ins_alloc_kinds(MirAllocKind::TUPLE, vec![s, a, a], k).unwrap();
        let (r, _) = m.ins_call(Label(1), vec![tup], &word_abi(1, MirTy::I64)).unwrap();
        let mut bodies = vec![len3, main_of(m, r)];
        assert_eq!(wide_call_twins(&mut bodies), 1);
        let twin = bodies.iter().find(|b| b.name == "len3$words").unwrap();
        assert_eq!(twin.mir.params.len(), 3);
        assert_eq!(twin.mir.ty(twin.mir.params[0]), MirTy::HeapRef);
        assert_eq!(allocs(&bodies[1].mir), 0);
    }

    /// An instance of value class 7 with `fields` in it, stored as `new` does.
    fn instance(b: &mut MirBuilder, fields: &[ValueId]) -> ValueId {
        b.mark_value_object(7, ValueClass::default());
        let kind = MirAllocKind::Object { type_id: 7, nfields: fields.len() as u32 };
        let o = b.ins_alloc_kinds(kind, Vec::new(), kinds(&vec![common::WORD_SCALAR; fields.len()])).unwrap();
        let o = b.ins_gc_barrier(MirGcKind::Safepoint, o).unwrap();
        for (i, &v) in fields.iter().enumerate() {
            b.ins_field_store(o, v, i as u32, true).unwrap();
        }
        o
    }

    #[test]
    fn a_written_instance_goes_as_its_words_and_comes_back() {
        // bump(c) { c.0 = c.0 + c.1; return 0 }
        // main(a) { c = new C(a, a, a); bump(c); return c.0 + c.2 }
        let mut b = MirBuilder::new("bump");
        let c = b.add_param(MirTy::HeapRef).unwrap();
        let x = b.ins_product_load(c, 0, MirTy::I64).unwrap();
        let y = b.ins_product_load(c, 1, MirTy::I64).unwrap();
        let s = b.ins_binop(MirBinOp::Add, x, y).unwrap();
        b.ins_field_store(c, s, 0, true).unwrap();
        let z = b.ins_const(MirConst::I64(0)).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(z)).unwrap();
        let bump = NativeBody { name: "bump".into(), entry: Some(Label(1)), mir: b.finish().unwrap() };
        let mut m = MirBuilder::new("main");
        let a = m.add_param(MirTy::I64).unwrap();
        let c = instance(&mut m, &[a, a, a]);
        let _ = m.ins_call(Label(1), vec![c], &word_abi(1, MirTy::I64)).unwrap();
        let x = m.ins_product_load(c, 0, MirTy::I64).unwrap();
        let y = m.ins_product_load(c, 2, MirTy::I64).unwrap();
        let r = m.ins_binop(MirBinOp::Add, x, y).unwrap();
        let mut bodies = vec![bump, main_of(m, r)];
        assert_eq!(wide_call_twins(&mut bodies), 1);
        assert_eq!(allocs(&bodies[1].mir), 0);
        // Two words in, not the field it never reads; one written word out.
        let twin = bodies.iter().find(|b| b.name == "bump$words").unwrap();
        assert_eq!(twin.mir.params.len(), 2);
        assert_eq!(ret_words(&twin.mir), 2);
        twin.mir.verify().unwrap();
        bodies[1].mir.verify().unwrap();
    }

    #[test]
    fn an_option_argument_goes_as_its_words_and_a_flag() {
        // first(o) = o.0 (read past a `Some` test), called with a `Some`
        // of a fresh tuple and with a `None`.
        let mut b = MirBuilder::new("first");
        let o = b.add_param(MirTy::NicheOpt).unwrap();
        let _ = b.ins_not(o).unwrap();
        let t = b.ins_cast(MirCastKind::Word, MirTy::HeapRef, o).unwrap();
        let x = b.ins_product_load(t, 0, MirTy::I64).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(x)).unwrap();
        let first = NativeBody { name: "first".into(), entry: Some(Label(1)), mir: b.finish().unwrap() };
        let mut m = MirBuilder::new("main");
        let a = m.add_param(MirTy::I64).unwrap();
        let tup = m.ins_alloc_kinds(MirAllocKind::TUPLE, vec![a, a, a], scalar3()).unwrap();
        let some = m.ins_cast(MirCastKind::Word, MirTy::NicheOpt, tup).unwrap();
        let niche_abi = CallAbi { params: vec![MirTy::NicheOpt], ret: MirTy::I64, ret_hi: None };
        let (r1, _) = m.ins_call(Label(1), vec![some], &niche_abi).unwrap();
        let zero = m.ins_const(MirConst::I64(0)).unwrap();
        let none = m.ins_cast(MirCastKind::Word, MirTy::NicheOpt, zero).unwrap();
        let (r2, _) = m.ins_call(Label(1), vec![none], &niche_abi).unwrap();
        let r = m.ins_binop(crate::mir::MirBinOp::Add, r1, r2).unwrap();
        let mut bodies = vec![first, main_of(m, r)];
        assert_eq!(wide_call_twins(&mut bodies), 2);
        // The one word it reads: not the others, nor a flag nothing tests.
        assert_eq!(params_of(&bodies, "first$words"), 1);
        assert_eq!(allocs(&bodies[1].mir), 0);
    }

    #[test]
    fn a_result_argument_goes_as_its_words_and_a_flag() {
        // first(r) = r.0 + (r & 1) + len(r ^ 1): an `Ok`'s item, its tag
        // and an `Err`'s payload, called with an `Ok` of a fresh tuple and
        // with an `Err` of a string.
        let mut b = MirBuilder::new("first");
        let r = b.add_param(MirTy::NicheRes).unwrap();
        let one = b.ins_const(MirConst::I64(1)).unwrap();
        let bit = b.ins_binop(MirBinOp::BitAnd, r, one).unwrap();
        let t = b.ins_cast(MirCastKind::Word, MirTy::HeapRef, r).unwrap();
        let x = b.ins_product_load(t, 0, MirTy::I64).unwrap();
        let e = b.ins_binop(MirBinOp::Xor, r, one).unwrap();
        let e = b.ins_cast(MirCastKind::Word, MirTy::HeapRef, e).unwrap();
        let n = b.ins_array_len(e).unwrap();
        let s = b.ins_binop(MirBinOp::Add, x, bit).unwrap();
        let s = b.ins_binop(MirBinOp::Add, s, n).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(s)).unwrap();
        let first = NativeBody { name: "first".into(), entry: Some(Label(1)), mir: b.finish().unwrap() };
        let mut m = MirBuilder::new("main");
        let a = m.add_param(MirTy::I64).unwrap();
        let text = m.add_param(MirTy::HeapRef).unwrap();
        let tup = m.ins_alloc_kinds(MirAllocKind::TUPLE, vec![a, a, a], scalar3()).unwrap();
        let ok = m.ins_cast(MirCastKind::Word, MirTy::NicheRes, tup).unwrap();
        let res_abi = CallAbi { params: vec![MirTy::NicheRes], ret: MirTy::I64, ret_hi: None };
        let (r1, _) = m.ins_call(Label(1), vec![ok], &res_abi).unwrap();
        let one = m.ins_const(MirConst::I64(1)).unwrap();
        let err = m.ins_binop(MirBinOp::BitOr, text, one).unwrap();
        let (r2, _) = m.ins_call(Label(1), vec![err], &res_abi).unwrap();
        let r = m.ins_binop(MirBinOp::Add, r1, r2).unwrap();
        let mut bodies = vec![first, main_of(m, r)];
        assert_eq!(wide_call_twins(&mut bodies), 2);
        // The `Ok` word it reads, which the `Err` payload shares, and the
        // tag; the `Ok`'s two others are not passed.
        assert_eq!(params_of(&bodies, "first$words"), 2);
        assert_eq!(allocs(&bodies[1].mir), 0);
        let twin = bodies.iter().find(|b| b.name == "first$words").unwrap();
        twin.mir.verify().unwrap();
        bodies[1].mir.verify().unwrap();
    }

    #[test]
    fn a_boxed_result_with_a_number_err_goes_as_its_words_and_a_tag() {
        // total(r) = match r { Ok(t) => t.0 + t.1 + t.2, Err(e) => e },
        // called with an `Ok` of a fresh tuple and with an `Err` of a number.
        let mut b = MirBuilder::new("total");
        let r = b.add_param(MirTy::HeapRef).unwrap();
        let (ok, err) = (b.create_block(), b.create_block());
        let t = b.ins_match_payload(r, 0, MirTy::HeapRef).unwrap();
        b.jump_if_match(r, 0, vec![t], ok, err).unwrap();
        b.switch_to_block(err);
        let e = b.ins_match_payload(r, 0, MirTy::I64).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(e)).unwrap();
        b.switch_to_block(ok);
        let x = b.ins_product_load(t, 0, MirTy::I64).unwrap();
        let y = b.ins_product_load(t, 1, MirTy::I64).unwrap();
        let z = b.ins_product_load(t, 2, MirTy::I64).unwrap();
        let s = b.ins_binop(MirBinOp::Add, x, y).unwrap();
        let s = b.ins_binop(MirBinOp::Add, s, z).unwrap();
        b.ret(Some(s)).unwrap();
        let total = NativeBody { name: "total".into(), entry: Some(Label(1)), mir: b.finish().unwrap() };
        let mut m = MirBuilder::new("main");
        let a = m.add_param(MirTy::I64).unwrap();
        let tup = m.ins_alloc_kinds(MirAllocKind::TUPLE, vec![a, a, a], scalar3()).unwrap();
        let okv = m.ins_alloc_kinds(MirAllocKind::Enum { tag: 0 }, vec![tup], kinds(&[common::WORD_POINTER])).unwrap();
        let (r1, _) = m.ins_call(Label(1), vec![okv], &word_abi(1, MirTy::I64)).unwrap();
        let errv = m.ins_alloc_kinds(MirAllocKind::Enum { tag: 1 }, vec![a], kinds(&[common::WORD_SCALAR])).unwrap();
        let (r2, _) = m.ins_call(Label(1), vec![errv], &word_abi(1, MirTy::I64)).unwrap();
        let r = m.ins_binop(MirBinOp::Add, r1, r2).unwrap();
        let mut bodies = vec![total, main_of(m, r)];
        assert_eq!(wide_call_twins(&mut bodies), 2);
        // Three `Ok` words, one shared with the `Err` payload, and a tag.
        assert_eq!(params_of(&bodies, "total$words"), 4);
        assert_eq!(allocs(&bodies[1].mir), 0);
        let twin = bodies.iter().find(|b| b.name == "total$words").unwrap();
        assert!(twin.mir.blocks.iter().all(|b| !matches!(b.term, Some(Terminator::JumpIfMatch { .. }))));
        twin.mir.verify().unwrap();
        bodies[1].mir.verify().unwrap();
    }

    #[test]
    fn an_enum_of_three_variants_goes_as_its_overlaid_words_and_a_tag() {
        // pick(e) = match e { A(x, y) => x + y, B(f) => 1, C => 0 }, called
        // with each variant; `A`'s first word and `B`'s float share a word.
        let mut b = MirBuilder::new("pick");
        let e = b.add_param(MirTy::HeapRef).unwrap();
        let (a, not_a, bb, c) = (b.create_block(), b.create_block(), b.create_block(), b.create_block());
        let x = b.ins_match_payload(e, 0, MirTy::I64).unwrap();
        let y = b.ins_match_payload(e, 1, MirTy::I64).unwrap();
        b.jump_if_match(e, 0, vec![x, y], a, not_a).unwrap();
        b.switch_to_block(not_a);
        let f = b.ins_match_payload(e, 0, MirTy::F64).unwrap();
        b.jump_if_match(e, 1, vec![f], bb, c).unwrap();
        b.switch_to_block(bb);
        let one = b.ins_const(MirConst::I64(1)).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(one)).unwrap();
        b.switch_to_block(c);
        let zero = b.ins_const(MirConst::I64(0)).unwrap();
        b.ret(Some(zero)).unwrap();
        b.switch_to_block(a);
        let s = b.ins_binop(MirBinOp::Add, x, y).unwrap();
        b.ret(Some(s)).unwrap();
        let pick = NativeBody { name: "pick".into(), entry: Some(Label(1)), mir: b.finish().unwrap() };
        let mut m = MirBuilder::new("main");
        let n = m.add_param(MirTy::I64).unwrap();
        let fl = m.ins_const(MirConst::F64(1.5f64.to_bits())).unwrap();
        let av = m.ins_alloc_kinds(MirAllocKind::Enum { tag: 0 }, vec![n, n], kinds(&[common::WORD_SCALAR, common::WORD_SCALAR])).unwrap();
        let (r1, _) = m.ins_call(Label(1), vec![av], &word_abi(1, MirTy::I64)).unwrap();
        let bv = m.ins_alloc_kinds(MirAllocKind::Enum { tag: 1 }, vec![fl], kinds(&[common::WORD_SCALAR])).unwrap();
        let (r2, _) = m.ins_call(Label(1), vec![bv], &word_abi(1, MirTy::I64)).unwrap();
        let cv = m.ins_alloc_kinds(MirAllocKind::Enum { tag: 2 }, vec![], kinds(&[])).unwrap();
        let (r3, _) = m.ins_call(Label(1), vec![cv], &word_abi(1, MirTy::I64)).unwrap();
        let r = m.ins_binop(MirBinOp::Add, r1, r2).unwrap();
        let r = m.ins_binop(MirBinOp::Add, r, r3).unwrap();
        let mut bodies = vec![pick, main_of(m, r)];
        assert_eq!(wide_call_twins(&mut bodies), 3);
        // `A`'s two words (the first shared with `B`'s) and a tag.
        assert_eq!(params_of(&bodies, "pick$words"), 3);
        assert_eq!(allocs(&bodies[1].mir), 0);
        let twin = bodies.iter().find(|b| b.name == "pick$words").unwrap();
        assert!(twin.mir.blocks.iter().all(|b| !matches!(b.term, Some(Terminator::JumpIfMatch { .. }))));
        twin.mir.verify().unwrap();
        bodies[1].mir.verify().unwrap();
    }
}

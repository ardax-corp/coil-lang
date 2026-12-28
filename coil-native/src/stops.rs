//! Stops for a debugger: native code's half of `coil debug`
//! (docs/internals/debugger.md).
//!
//! A program compiled with its stops ([`AotEntryPoints::stops`]) calls the
//! function the word [`DEBUG_HOOK`] points at before each op of its own
//! bodies, and before a panic unwinds one. Each frame keeps the op it stands
//! at and the words of its locals in a record on its stack, whose address
//! the hook gets: a debugger reads the frames of a stopped program there.
//!
//! Ops are numbered across the program, which is not optimized for it.
//!
//! [`AotEntryPoints::stops`]: crate::AotEntryPoints::stops
use std::collections::HashMap;

use common::DebugLoc;
use compiler::native_mir::{MirFunc, NativeBody, ValueId};

/// The exported word with the address of the [`DebugHook`].
pub const DEBUG_HOOK: &str = "coil_debug_hook";

/// Called on the program's stack with the runtime's context, the frame's
/// record and what comes next: [`EVENT_OP`], [`EVENT_LEAVE`], or a panic, `1 +` its trap
/// code. The record's first word is the frame's op by number, and one word
/// per local follows, in the order of [`locals`].
pub type DebugHook = unsafe extern "C" fn(ctx: *mut u8, frame: *const u64, event: u64);

/// The hook's event before an op.
pub const EVENT_OP: u64 = 0;

/// The hook's event where the frame ends, in a return or a tail call: what
/// the stack holds next may lie over its record or below it.
pub const EVENT_LEAVE: u64 = u64::MAX;

/// The word of a local nothing has bound yet: a NaN no program computes, and
/// no object's address.
pub const NOT_BOUND: u64 = 0xfff7_c011_deb0_9001;

/// The ops of a program's bodies, numbered.
#[derive(Clone, Debug, Default)]
pub struct Stops {
    /// Each op's source location, by its number.
    pub locs: Vec<DebugLoc>,
    /// Each body's first op, by its name, in the order of the numbers.
    pub entries: Vec<(String, u32)>,
}

impl Stops {
    /// Number the ops of the program's bodies: each block's, then its
    /// terminator. The runtime's bodies and the native start have none.
    pub fn number(bodies: &[NativeBody]) -> Self {
        let mut stops = Self::default();
        for b in bodies.iter().filter(|b| !common::is_runtime_body(&b.name) && b.name != crate::START_NAME) {
            stops.entries.push((b.name.clone(), stops.locs.len() as u32));
            for block in &b.mir.blocks {
                for inst in &block.insts {
                    let dest = inst.dest();
                    let loc = b.mir.op_locs.get(&dest).or_else(|| b.mir.value_locs.get(&dest));
                    stops.locs.push(loc.copied().unwrap_or_else(DebugLoc::unknown));
                }
                stops.locs.push(b.mir.term_locs.get(&block.id).copied().unwrap_or_else(DebugLoc::unknown));
            }
        }
        stops
    }
}

/// The locals a frame of `f` keeps, by number: its parameters and what its
/// values are bound to (`MirFunc::local_binds`).
pub fn locals(f: &MirFunc) -> Vec<u32> {
    let mut locals: Vec<u32> = (0..f.params.len() as u32).chain(f.local_binds.iter().map(|(l, _)| l.0)).collect();
    locals.sort_unstable();
    locals.dedup();
    locals
}

/// Where the lowering of a body with stops keeps its record.
pub(crate) struct Frame {
    pub hook: cranelift_codegen::ir::GlobalValue,
    pub sig: cranelift_codegen::ir::SigRef,
    pub slot: cranelift_codegen::ir::StackSlot,
    /// The words of its locals.
    pub words: usize,
    /// Each block's first op.
    pub blocks: Vec<u32>,
    /// The record's words each value goes to, as it is defined.
    pub binds: HashMap<ValueId, Vec<u32>>,
}

/// Each block's first op, from the body's `first`, and the words each value
/// goes to.
pub(crate) fn layout(f: &MirFunc, first: u32) -> (Vec<u32>, HashMap<ValueId, Vec<u32>>, usize) {
    let mut next = first;
    let blocks = f
        .blocks
        .iter()
        .map(|b| {
            let at = next;
            next += b.insts.len() as u32 + 1;
            at
        })
        .collect();
    let locals = locals(f);
    let word = |local: u32| locals.binary_search(&local).expect("one of the body's locals") as u32 + 1;
    let mut binds: HashMap<ValueId, Vec<u32>> = HashMap::new();
    let params = f.params.iter().enumerate().map(|(i, p)| (i as u32, *p));
    for (local, value) in params.chain(f.local_binds.iter().map(|&(l, v)| (l.0, v))) {
        let words = binds.entry(value).or_default();
        if !words.contains(&word(local)) {
            words.push(word(local));
        }
    }
    (blocks, binds, locals.len())
}

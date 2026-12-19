//! Precise frame roots from Cranelift's stack maps: a prototype, checked
//! against the conservative scan (`docs/internals/memory-in-coil.md`,
//! "Precise frame roots").
//!
//! A tracing program compiled with `COIL_STACK_MAPS=1` declares its
//! reference values to Cranelift, which spills those live across each call
//! and records, at the call's return address, which stack slots hold them
//! (`MachBuffer::user_stack_maps`). The JIT registers those maps here
//! ([`register`]). The collector still marks from every word the
//! conservative scan finds; the comparison only walks the same stacks again,
//! reads the slots the maps name, and reports what a precise scan of those
//! frames would have kept.
//!
//! The walk finds a frame by its return address. On x86-64 a call pushes
//! it, so the word at address `a` that is a mapped return address belongs
//! to a frame whose stack pointer at the call was `a + 8`, and whose
//! sized area spans the map's `span` bytes from there.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

/// One call site's map: the frame size at the call, and the offsets from
/// the stack pointer at the call of the slots that hold references.
pub struct Site {
    pub span: u32,
    pub slots: Box<[u32]>,
}

/// One program's maps, by absolute return address.
struct Table {
    id: usize,
    low: usize,
    high: usize,
    sites: HashMap<usize, Site>,
}

static TABLES: Mutex<Vec<Table>> = Mutex::new(Vec::new());
static NEXT: AtomicUsize = AtomicUsize::new(1);

/// Keeps a program's maps registered until it drops, as its code goes.
pub struct Registration(usize);

impl Drop for Registration {
    fn drop(&mut self) {
        TABLES.lock().retain(|t| t.id != self.0);
    }
}

/// Register `sites`, keyed by absolute return address, for the life of the
/// code they describe. `None` when there are none.
pub fn register(sites: HashMap<usize, Site>) -> Option<Registration> {
    let low = *sites.keys().min()?;
    let high = sites.keys().max()? + 1;
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    TABLES.lock().push(Table { id, low, high, sites });
    Some(Registration(id))
}

/// `COIL_STACK_MAPS=precise`: the collector reads the mapped frames by
/// their maps alone, not word by word (an experiment that finds the
/// references a map misses: they are freed while in use).
pub fn precise_only() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("COIL_STACK_MAPS").as_deref() == Ok("precise"))
}

/// Any program's maps are registered: a tracing collection compares.
pub(crate) fn any() -> bool {
    !TABLES.lock().is_empty()
}

/// What a precise scan of the mapped frames finds, next to the
/// conservative scan of the same stacks.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Walk {
    /// Frames found by a mapped return address.
    pub frames: usize,
    /// Slots the maps name in them.
    pub slots: usize,
    /// The words those slots hold.
    pub precise: Vec<u64>,
    /// Every word of those frames' sized areas, the slots included: what
    /// the conservative scan read there.
    pub framed: Vec<u64>,
}

/// Walk `spans` (each a first address and its words) for mapped frames.
pub(crate) fn walk(spans: &[(usize, Vec<u64>)]) -> Walk {
    let tables = TABLES.lock();
    let mut out = Walk::default();
    if !cfg!(target_arch = "x86_64") {
        return out;
    }
    for (start, words) in spans {
        let end = start + words.len() * 8;
        let word_at = |addr: usize| (addr >= *start && addr + 8 <= end && addr.is_multiple_of(8)).then(|| words[(addr - start) / 8]);
        for (i, &w) in words.iter().enumerate() {
            let w = w as usize;
            let Some(site) = tables.iter().find(|t| (t.low..t.high).contains(&w)).and_then(|t| t.sites.get(&w)) else {
                continue;
            };
            let sp = start + i * 8 + 8;
            out.frames += 1;
            for &off in &site.slots {
                if let Some(word) = word_at(sp + off as usize) {
                    out.slots += 1;
                    out.precise.push(word);
                }
            }
            let mut at = sp;
            while at < sp + site.span as usize {
                if let Some(word) = word_at(at) {
                    out.framed.push(word);
                }
                at += 8;
            }
        }
    }
    out
}

/// `words` with one occurrence of each word of `framed` taken out, and the
/// `precise` words put in: the conservative words a collection would mark
/// from had it read the mapped frames precisely.
pub(crate) fn precise_words(words: &[u64], walk: &Walk) -> Vec<u64> {
    let mut left: HashMap<u64, usize> = HashMap::new();
    for &w in &walk.framed {
        *left.entry(w).or_default() += 1;
    }
    let mut out: Vec<u64> = words
        .iter()
        .copied()
        .filter(|w| match left.get_mut(w) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .collect();
    out.extend_from_slice(&walk.precise);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mapped_return_address_names_its_frame_slots() {
        let ret = 0x5000_0000usize;
        let mut sites = HashMap::new();
        sites.insert(ret, Site { span: 24, slots: vec![8].into_boxed_slice() });
        let _keep = register(sites).unwrap();
        // [ret][slot 0][slot 8 = ref][slot 16][saved fp]
        let words = vec![ret as u64, 7, 0xabc0, 9, 0x1];
        let walk = walk(&[(0x1000, words)]);
        if cfg!(target_arch = "x86_64") {
            assert_eq!((walk.frames, walk.slots), (1, 1));
            assert_eq!(walk.precise, vec![0xabc0]);
            assert_eq!(walk.framed, vec![7, 0xabc0, 9]);
            let kept = precise_words(&[1, 7, 0xabc0, 9, 7], &walk);
            assert_eq!(kept, vec![1, 7, 0xabc0]);
        }
    }

    #[test]
    fn a_dropped_registration_maps_nothing() {
        let ret = 0x6000_0000usize;
        let mut sites = HashMap::new();
        sites.insert(ret, Site { span: 8, slots: vec![0].into_boxed_slice() });
        drop(register(sites));
        let walk = walk(&[(0x1000, vec![ret as u64, 5])]);
        assert_eq!(walk.frames, 0);
    }
}

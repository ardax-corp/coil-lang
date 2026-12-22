//! The heap: allocation, collection, and the run-time switches for both.

/// The archive strategy code is only an index into this build's sealed
/// Coil capability results. No profile is reconstructed from host defaults.
#[inline]
pub(crate) fn capabilities(strategy: common::MemoryStrategy) -> common::MemoryCapabilities {
    const TABLE: &[u8; 5 * common::MemoryStrategy::ALL.len()] =
        include_bytes!(concat!(env!("OUT_DIR"), "/strategy_caps.bin"));
    let base = usize::from(strategy.code()) * 5;
    common::MemoryCapabilities::from_values(std::array::from_fn(|i| TABLE[base+i] != 0))
}

mod addr_hash;
mod heap;
mod orphans;
pub(crate) mod rawbuf;
pub use rawbuf::{ByteAllocator, RawBuf};
mod slab;
mod strbuf;
mod vector;
pub use vector::Vector;

pub use addr_hash::*;
pub use heap::*;
#[cfg(coil_linked_lifetime)]
pub(crate) const FINALIZED_BIT: u8 = heap::FLAG_FINALIZED;
pub use orphans::{adopt_orphan, let_go_of_heap, reap_orphans};
pub use slab::{Bump, HeapId, FREE_LINK, published_may_contain, published_owner, orphans_due, published_span, remote_free};
pub use strbuf::{SLICEABLE_MIN, StrData};
pub(crate) use strbuf::{shared_layout, Retention};

use std::sync::atomic::{AtomicU8, Ordering};

/// The alignment of every heap object's address: a word's. A pointer word
/// at an address off it names no object. 8 on 64-bit targets, 4 on wasm32,
/// where an object's slot may start at any multiple of 4.
pub(crate) const OBJECT_ALIGN: u64 = std::mem::align_of::<usize>() as u64;

/// What a run does at a compiled early free (`--early-free`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarlyFreeMode {
    /// Free the object (the default).
    Free,
    /// Free nothing.
    Off,
    /// Free nothing, and abort when the next mark still reaches an object
    /// an early free gave up.
    Check,
}

static EARLY_FREE: AtomicU8 = AtomicU8::new(0);

/// What compiled early frees do in this process (`--early-free`).
pub fn set_early_free_mode(mode: EarlyFreeMode) {
    EARLY_FREE.store(mode as u8, Ordering::Relaxed);
}

pub fn early_free_mode() -> EarlyFreeMode {
    match EARLY_FREE.load(Ordering::Relaxed) {
        1 => EarlyFreeMode::Off,
        2 => EarlyFreeMode::Check,
        _ => EarlyFreeMode::Free,
    }
}

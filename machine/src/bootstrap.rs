//! Target-compiled Coil hooks for heaps without a complete program.
use std::sync::atomic::{AtomicU64, Ordering};

/// Evaluate one raw operation of the restricted memory MIR.
///
/// # Safety
/// The caller must provide the context and valid spans for the operation,
/// including exclusive access for stores and aligned shared atomic words.
#[inline(always)]
pub unsafe fn primitive(ctx: *const u64, id: u16, [a, b, c]: [u64; 3], atomic: bool) -> u64 {
    use crate::native::{STRATEGY_BUMPS, STRATEGY_COUNTS};
    // SAFETY: these are the compiler's embedded memory hooks. A page
    // service context contains the provider followed by its stock entry.
    unsafe {
        match id {
            common::MEM_COUNTERS_ID => *ctx.add(STRATEGY_COUNTS),
            common::MEM_BUMPS_ID => *ctx.add(STRATEGY_BUMPS),
            common::MEM_LAYOUT_ID => crate::layout_value(a as i64) as u64,
            common::NUM_WRAPPING_ADD_ID => a.wrapping_add(b),
            common::NUM_WRAPPING_SUB_ID => a.wrapping_sub(b),
            common::NUM_WRAPPING_MUL_ID => a.wrapping_mul(b),
            common::MEM_LOAD8_ID => (a as *const u8).read() as u64,
            common::MEM_LOAD32_ID => (a as *const u32).read_unaligned() as u64,
            common::MEM_LOAD64_ID if atomic => {
                AtomicU64::from_ptr(a as *mut u64).load(Ordering::Acquire)
            }
            common::MEM_LOAD64_ID => (a as *const u64).read_unaligned(),
            common::MEM_STORE8_ID => {
                (a as *mut u8).write(b as u8);
                0
            }
            common::MEM_STORE64_ID => {
                (a as *mut u64).write_unaligned(b);
                0
            }
            common::MEM_CAS64_ID => AtomicU64::from_ptr(a as *mut u64)
                .compare_exchange(b, c, Ordering::SeqCst, Ordering::SeqCst)
                .unwrap_or_else(|old| old),
            common::MEM_COPY_ID
            | common::MEM_HOST_AVAILABLE_ID..=common::MEM_HOST_FREE_ID
            | common::MEM_OS_MAP_ID
            | common::MEM_OS_UNMAP_ID
            | common::MEM_OS_RELEASE_ID => {
                let provider = std::mem::transmute::<
                    usize,
                    unsafe extern "C" fn(u64, u64, u64, u64) -> u64,
                >(*ctx as usize);
                let arg = if matches!(id, common::MEM_COPY_ID | common::MEM_HOST_RESIZE_ID) {
                    c
                } else {
                    *ctx.add(1)
                };
                provider(u64::from(id), a, b, arg)
            }
            _ => panic!("unexpected slab primitive {id}"),
        }
    }
}

#[allow(unused_mut, unused_variables, unused_assignments, dead_code, clippy::all)]
mod generated {
    use super::primitive;
    include!(concat!(env!("OUT_DIR"), "/slab.rs"));
}
pub(crate) use generated::*;

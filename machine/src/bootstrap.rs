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
            common::MEM_STORE32_ID => {
                (a as *mut u32).write_unaligned(b as u32);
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

// These are declarations only. Both backends link the same reserved
// Coil bodies and the same raw primitive ABI.
macro_rules! bootstrap_entries {
    ($($name:ident),*) => {
        // Byte hooks require a program-owned provider and are never called on a bare heap.
        #[allow(dead_code)]
        unsafe extern "C" {
            #[link_name = "coil_bootstrap_refill"]
            pub(crate) fn refill(ctx: *const u64, a: u64, b: u64) -> u64;
            $(
                #[link_name = concat!("coil_bootstrap_", stringify!($name))]
                pub(crate) fn $name(ctx: *const u64, a: u64, b: u64) -> u64;
            )*
        }
    };
}
common::slab_entries!(bootstrap_entries);

// The build-time-only entries (`common::BOOTSTRAP_HOOKS`).
unsafe extern "C" {
    #[link_name = "coil_bootstrap_root_set"]
    pub(crate) fn root_set(ctx: *const u64, a: u64, b: u64) -> u64;
    #[link_name = "coil_bootstrap_next_threshold"]
    pub(crate) fn next_threshold(ctx: *const u64, a: u64, b: u64) -> u64;
    #[link_name = "coil_bootstrap_adoptable"]
    pub(crate) fn adoptable(ctx: *const u64, facts: u64, resident: u64) -> u64;
    #[link_name = "coil_bootstrap_adoption_counts"]
    pub(crate) fn adoption_counts(ctx: *const u64, counts: u64, interval: u64) -> u64;
    #[link_name = "coil_bootstrap_stock_limits"]
    pub(crate) fn stock_limits(ctx: *const u64, caps: u64, unused: u64) -> u64;
    #[link_name = "coil_bootstrap_stock_budget"]
    pub(crate) fn stock_budget(ctx: *const u64, snapshot: u64, requested: u64) -> u64;
    #[link_name = "coil_bootstrap_release_push"]
    pub(crate) fn release_push(ctx: *const u64, list: u64, rec: u64) -> u64;
    #[link_name = "coil_bootstrap_release_take"]
    pub(crate) fn release_take(ctx: *const u64, list: u64, key: u64) -> u64;
    #[link_name = "coil_bootstrap_region_chunk"]
    pub(crate) fn region_chunk(ctx: *const u64, cursor: u64, rec: u64) -> u64;
    #[link_name = "coil_bootstrap_chunk_register"]
    pub(crate) fn chunk_register(ctx: *const u64, roots: u64, request: u64) -> u64;
    #[link_name = "coil_bootstrap_slot_owner"]
    pub(crate) fn slot_owner(ctx: *const u64, roots: u64, addr: u64) -> u64;
    #[link_name = "coil_bootstrap_adopt_list"]
    pub(crate) fn adopt_list(ctx: *const u64, map: u64, request: u64) -> u64;
    #[link_name = "coil_bootstrap_free_rows"]
    pub(crate) fn free_rows(ctx: *const u64, table: u64, request: u64) -> u64;
    #[link_name = "coil_bootstrap_prepare_scan"]
    pub(crate) fn prepare_scan(ctx: *const u64, tally: u64, request: u64) -> u64;
    #[link_name = "coil_bootstrap_count_free_slots"]
    pub(crate) fn count_free_slots(ctx: *const u64, rows: u64, request: u64) -> u64;
    #[link_name = "coil_bootstrap_filter_free_slots"]
    pub(crate) fn filter_free_slots(ctx: *const u64, rows: u64, request: u64) -> u64;
    #[link_name = "coil_bootstrap_prune_nursery_chunks"]
    pub(crate) fn prune_nursery_chunks(ctx: *const u64, head: u64, empty: u64) -> u64;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn coil_bootstrap_primitive(
    ctx: *const u64,
    id: u64,
    a: u64,
    b: u64,
    c: u64,
    atomic: u64,
) -> u64 {
    // SAFETY: the embedded hooks use the same validated spans as native entries.
    unsafe { primitive(ctx, id as u16, [a, b, c], atomic != 0) }
}

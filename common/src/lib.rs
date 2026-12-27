//! Shared types for the coil compiler and runtime.

mod archive;
mod array_vec;
mod builtins;
pub mod c_abi;
mod caps;
mod debug;
mod deep;
mod effects;
pub mod ext;
mod ffi;
pub mod hash_seed;
mod host;
mod interner;
pub mod int_arith;
mod lane;
mod memory;
pub mod native_alloc;
mod package;
pub mod rt_layout;
mod seekable_iter;
mod site_report;
mod snapshot;
mod source_pos;
mod startup;
mod value;

pub use archive::*;
pub use array_vec::*;
pub use builtins::*;
pub use caps::{Caps, open_mode_caps};
pub use debug::*;
pub use deep::deep_stack;
pub use startup::{NATIVE_START_NAME, PAR_FORK_PREFIX, TEST_CASE_WRAPPER, hidden_frame, PAR_LOOP_FORK_PREFIX, PAR_LOOP_WORKER_PREFIX, ParLoopFn, StartupOp, par_fork_fn, par_loop_fn};
pub use effects::EffectFlags;
pub use ffi::tag;
pub use ffi::*;
pub use host::*;
pub use interner::*;
pub use lane::*;
pub use site_report::{SiteReport, native_site_report};
pub use memory::{MemoryCapabilities, MemoryOptions, MemoryStrategy, RUNTIME_ENTRIES, RUNTIME_BODIES, RUNTIME_CALLBACK_ENTRIES, RUNTIME_CODE_BODIES, RUNTIME_DEBUG_ENTRIES, DEBUG_KINDS, DEBUG_OBJECT_WORDS, DEBUG_TASK_WORDS, RUNTIME_EMBED_ALLOC, RUNTIME_EMBED_ENTRIES, RUNTIME_EMBED_NEW, RUNTIME_HOST_FAMILIES, RUNTIME_INSIDE_BODIES, RUNTIME_LOADER_ENTRIES, RUNTIME_SIGNAL_ENTRY, RUNTIME_TEXTS, RUNTIME_THREAD_BODIES, RUNTIME_THREAD_ENTRY, RUNTIME_TRACE_ALLOC, UNSENT_STREAM_PANIC, is_runtime_body, runtime_entries, runtime_host_entry, SLAB_HOOKS, SLAB_SYMBOLS, layout as memory_layout};
pub use package::*;
pub use seekable_iter::*;
pub use snapshot::*;
pub use source_pos::*;
pub use value::*;

#[macro_export]
macro_rules! promise {
    ($cond: expr) => {
        #[cfg(debug_assertions)]
        {
            debug_assert!($cond);
        }
        #[cfg(not(debug_assertions))]
        {
            unsafe { std::hint::assert_unchecked($cond) }
        }
    };
    ($cond: expr, $msg: literal) => {
        #[cfg(debug_assertions)]
        {
            debug_assert!($cond, $msg);
        }
        #[cfg(not(debug_assertions))]
        {
            unsafe { std::hint::assert_unchecked($cond) }
        }
    };
}

#[inline(always)]
#[cold]
fn cold() {}

#[inline(always)]
pub fn likely(b: bool) -> bool {
    {
        if !b {
            cold()
        }

        b
    }
}

#[inline(always)]
pub fn unlikely(b: bool) -> bool {
    if b {
        cold()
    }

    b
}

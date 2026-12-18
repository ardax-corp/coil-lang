//! Managed heap, and FFI runtime for coil programs.

mod apply;
pub mod atomics;
pub mod c_strings;
pub mod char_ord;
pub mod clock;
mod collect;
pub mod conservative;
pub mod debug;
mod driver;
pub mod embed;
pub mod entropy;
pub mod env;
mod ffi;
pub mod float_bits;
mod foreign;
mod format;
pub mod frozen;
pub mod fs;
pub mod gc_handles;
mod gen_fiber;
pub mod hash_seed;
pub mod host_allocator;
pub mod host_enum;
pub mod host_natives;
pub mod host_threads;
pub mod io;
mod io_handle;
pub mod io_reactor;
mod isolate;
pub mod key_index;
mod lanes;
mod locate;
pub mod map_table;
pub mod math_libm;
mod memory;
pub mod native;
pub mod num_ops;
pub mod os_pages;
pub mod packed_la;
pub mod process;
pub mod raw_mem;
pub mod reactor;
pub mod realtime;
mod roots;
mod runtime;
mod runtime_ffi;
pub mod runtime_wire;
pub mod signals;
mod simd;
mod stacks;
mod start;
pub mod str_bytes;
pub mod symbol;
mod task;
pub mod thread;
pub mod tty;
pub mod value_eq;
pub mod vec_ops;
mod worker;

/// Host native `(heap, args) -> value`. Arity lives in the wiring column, so
/// zero-arg clocks and three-arg vec helpers share this function type.
pub type HostValueFn = fn(&mut memory::Heap, &[common::Value]) -> common::Value;

pub use clock::CLOCK_WIRING;
pub use collect::swap_static_word_kinds;
pub use debug::{
    DebugController, DebugMemory, DebugObject, DebugTask, DebugTaskFrames, StepMode, StopReason,
};
pub use driver::{FFI_HOOK, FFI_LINKED_HOOK};
pub use embed::Embedded;
pub use env::ENV_WIRING;
pub use ffi::*;
pub use fs::FS_WIRING;
pub use gc_handles::{GC_COLLECT_NATIVE, GC_REGISTER_FINALIZER_NATIVE, GC_WIRING};
pub use host_natives::{
    AotHostGroup, CLOCK_MONO_NANOS_NATIVE, CLOCK_SLEEP_MS_NATIVE, CLOCK_WALL_NANOS_NATIVE,
    HostPush, build_standard_host_natives, core_host_groups, host_group_of, host_group_spans,
};
pub use isolate::{Isolate, IsolateProgram};
pub use memory::*;
pub use os_pages::{ChunkAllocator, set_chunk_allocator};
pub use packed_la::{
    PACKED_DOT, PACKED_MATMUL, PACKED_MATRIX_NEG, PACKED_MATRIX_ZIP, PACKED_VEC_ARITH, packed_dot,
    packed_matmul, packed_matrix_neg, packed_matrix_zip, packed_vec_arith,
};
pub use runtime_wire::class_kind_table;
pub use start::{NativeStart, run_natively, spawn_context, standard_host_natives};
pub use thread::{
    LiveThreadRegistry, ThreadErrorTag, ThreadProgram, join_undetached_threads,
    new_live_thread_registry,
};

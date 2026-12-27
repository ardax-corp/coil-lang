//! Where the runtime written in Coil keeps what a backend fills in or reads:
//! the block `main` hands it (`RT_*` in `compiler/src/prelude/rt.coil`).

/// How many trace sites the runtime written in Coil keeps for a panic.
pub const COIL_RT_TRACE_SITES: u32 = 256;

/// The bytes of the runtime's one global (`coil_rt_global`).
pub const RT_GLOBAL_BYTES: usize = 1088;

/// Where the runtime's state keeps the end of its heap's region, and the
/// end of what of it was ever used (`RT_HI`, `RT_NEXT`).
pub const COIL_RT_HI: usize = 8;
pub const COIL_RT_NEXT: usize = 16;

/// Where the runtime written in Coil keeps its size classes' slot sizes
/// in its state (`RT_CLASSES` in `compiler/src/prelude/rt.coil`), and how
/// many there may be.
pub const COIL_RT_CLASSES: usize = 2304;
pub const COIL_RT_MAX_CLASSES: usize = 64;
/// The bytes of the runtime's state past its size classes (`RT_GEN` on).
pub const COIL_RT_TAIL: usize = 960;
/// Where the runtime's state keeps `coil_rt::task_main`'s address
/// (`RT_TASK_MAIN`).
pub const COIL_RT_TASK_MAIN: i32 = 2632;
/// Where it keeps the thread's number (`RT_NUMBER`), and the header byte of
/// an object with a `drop` that names its thread (`HEADER_OWNER`).
pub const COIL_RT_NUMBER: i32 = 3472;
pub const COIL_HEADER_OWNER: i32 = 3;
/// Where it keeps `coil_rt::thread_free`'s address, then `thread_main`'s
/// (`RT_THREAD_FREE`, `RT_THREAD_MAIN`).
pub const COIL_RT_THREADS: i32 = 2728;
/// Where it keeps the stack `init` reserved for the program's start (0:
/// none), that stack's size and what the stack check leaves at its low
/// end (`RT_MAIN_STACK`, `DEEP_STACK_BYTES`, `GEN_GUARD` + `GEN_STACK_ROOM`).
pub const COIL_RT_MAIN_STACK: i32 = 2920;
/// Where it keeps the running stack's limit while a stop holds the
/// context's at -1 (`RT_REAL`).
pub const COIL_RT_REAL: i32 = 3168;
/// Where the state names the natives a `#[realtime]` call should not make
/// (`RT_BLOCKING`).
pub const COIL_RT_BLOCKING: i32 = 3008;
/// Where the state keeps `coil_rt::cycles`'s address (`RT_CYCLES`).
pub const COIL_RT_CYCLES: i32 = 3112;
/// Where the state says how objects are born (`RT_BORN`).
pub const COIL_RT_BORN: usize = 3312;
/// Where the state keeps the strategy's settings (`RT_CAPACITY`,
/// `RT_GC_LEAST`, `RT_GROWTH`, `RT_MAX_DEPTH`).
pub const COIL_RT_OPTIONS: usize = 3136;
/// Where it keeps the tables its calls of C functions read ([`CoilFfi`];
/// `RT_STRUCTS`, `RT_LINKED`, `RT_THUNKS`).
pub const COIL_RT_STRUCTS: i32 = 3208;
pub const COIL_RT_LINKED: i32 = 3216;
pub const COIL_RT_THUNKS: i32 = 3248;
pub const COIL_RT_DEEP_STACK: i64 = 256 << 20;
pub const COIL_RT_STACK_ROOM: i64 = 128 << 10;

/// The slot size of each size class of the runtime written in Coil: the
/// inline shapes' nursery classes, whose indexes native code bakes in,
/// then an array's slot and the generic slots (`GENERIC_SLOTS` in
/// `compiler/src/prelude/rt.coil`).
pub fn class_slots() -> Vec<u32> {
    let mut slots = common::rt_layout::INLINE_CLASS_SLOTS.to_vec();
    let array = common::rt_layout::layout_value(common::memory_layout::ARRAY_SIZE) as u32;
    slots.extend([array.next_multiple_of(16), 32, 64, 96, 128, 256]);
    slots
}


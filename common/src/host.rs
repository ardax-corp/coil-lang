//! Append-only HostInvoke catalog shared by compiler and runtime.
//!
//! Ids are the table index. New natives go at the end. Do not reorder or
//! reuse slots. Frozen: 119 = `stream_attach`, 120 = `stream_park` (both
//! panic stubs since `Stream.attach` / `Stream.park` were removed).
//! Append-only after that: 121–123 = `clock_*`, 124 = `result_unit_probe`.

use crate::{Caps, EffectFlags};

/// One standard host native: stable name, declared arity, HostInvoke id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostNative {
    pub name: &'static str,
    /// Declared arity (signature length). `thread_spawn` and `packed_vec_arith`
    /// also accept a range at runtime; the id still keys off this row.
    pub arity: u8,
    pub id: u16,
    /// What a call may do (purity, auto-par, LICM). Every row states it, so a
    /// new native cannot be added without deciding its effects.
    pub effects: EffectFlags,
    /// What a program must be granted to call it (`--allow-read`, …).
    /// `open` is refined by its mode argument at the call site
    /// ([`crate::open_mode_caps`]). Every row states it, so a new native
    /// cannot ship ungated by accident.
    pub caps: Caps,
    /// What the call can do to the frame that makes it ([`HostReach`]):
    /// [`HostReach::Runtime`] unless its row says `LEAF`.
    pub reach: HostReach,
}

/// What a host call can do to its caller's frame beyond its result. The
/// count pass ([`host_is_leaf`]) keeps a borrowed argument's or a live
/// owner's rooting across a call only when the call can reach it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostReach {
    /// It may panic (the frame unwinds there), collect, run code (a
    /// `drop`, a callback, another task) or overwrite or release a
    /// reference it can reach (an owner of something the frame borrows).
    Runtime,
    /// None of that: it reads its arguments, may write numbers or bytes
    /// into them or append counted copies of their words (it counts what
    /// it writes itself), and may return a fresh object. Making that object
    /// frees nothing and never collects: a collection it makes due runs at
    /// the caller's next safepoint.
    Leaf,
}

const LEAF: HostReach = HostReach::Leaf;

const fn fx(bits: u16) -> EffectFlags {
    EffectFlags::from_bits(bits)
}

const R: u16 = EffectFlags::RESIZE;
const PURE: EffectFlags = EffectFlags::empty();
const READ: EffectFlags = fx(EffectFlags::READ | R);
const WRITE: EffectFlags = fx(EffectFlags::WRITE);
const WRITE_R: EffectFlags = fx(EffectFlags::WRITE | R);
const READ_WRITE: EffectFlags = fx(EffectFlags::READ | EffectFlags::WRITE | R);
const NET: EffectFlags = fx(EffectFlags::NET | R);
const SUSPEND: EffectFlags = fx(EffectFlags::SUSPEND | R);
const ENV: EffectFlags = fx(EffectFlags::ENV | R);
const EXEC: EffectFlags = fx(EffectFlags::EXEC | R);
const HOST: EffectFlags = fx(EffectFlags::HOST);
const HOST_R: EffectFlags = fx(EffectFlags::HOST | R);
/// Reads nondeterministic host state into a fresh object (`entropy::bytes`).
const HOST_ALLOC: EffectFlags = fx(EffectFlags::HOST | EffectFlags::ALLOC);
const THREAD_R: EffectFlags = fx(EffectFlags::THREAD | R);
const GC_R: EffectFlags = fx(EffectFlags::GC | R);
const HEAP_R: EffectFlags = fx(EffectFlags::HEAP_MUT | R);
const PARK_R: EffectFlags = fx(EffectFlags::ATTACH_PARK | R);
/// Byte/string conversions and searches. Kept impure: `to_bytes` returns a
/// fresh mutable array each call, so MIR LICM must not hoist it out of a
/// loop (every iteration would then share one array).
const TEXT: EffectFlags = fx(EffectFlags::ALLOC);
const TEXT_R: EffectFlags = fx(EffectFlags::ALLOC | R);
const FFI_R: EffectFlags = fx(EffectFlags::FFI | R);
/// A write through a raw address (`mem::raw`): it can change any object.
const RAW_WRITE: EffectFlags = fx(EffectFlags::HOST | EffectFlags::HEAP_MUT | R);

const NO_CAP: Caps = Caps::NONE;
const OPEN: Caps = Caps::READ.union(Caps::WRITE);
const READ_FS: Caps = Caps::READ;
const WRITE_FS: Caps = Caps::WRITE;
const COPY_FS: Caps = Caps::READ.union(Caps::WRITE);
const NET_CAP: Caps = Caps::NET;
const ENV_CAP: Caps = Caps::ENV;
const EXEC_CAP: Caps = Caps::EXEC;
const EXIT_CAP: Caps = Caps::EXIT;

/// The HostInvoke catalog, one row per native:
///
/// ```text
/// id "name" (arity) effects, caps[, LEAF] [=> ID_CONST[, NATIVE_CONST]];
/// ```
///
/// A row without `LEAF` is [`HostReach::Runtime`], the safe default: a leaf
/// row the table forgets costs only the rooting it could have dropped.
/// Emits [`HOST_NATIVES`] in row order, plus `pub const ID_CONST: u16 = id`
/// and `pub const NATIVE_CONST: &str = "name"` for a row that names them
/// (`_` for no id const). The row's doc comments go on its consts. Ids are
/// literal and frozen: a row's id is its index, checked at compile time.
macro_rules! host_natives {
    ($( $(#[$doc:meta])* $id:literal $name:literal ($arity:literal) $fx:expr, $caps:expr $(, $reach:ident)? $(=> $idc:tt $(, $nc:ident)?)? ; )*) => {
        /// Standard host natives in HostInvoke id order.
        pub const HOST_NATIVES: &[HostNative] = &[
            $( HostNative { name: $name, arity: $arity, id: $id, effects: $fx, caps: $caps, reach: host_natives!(@reach $($reach)?) }, )*
        ];
        $( host_natives!(@consts [$(#[$doc])*] $id, $name $(, $idc $(, $nc)?)?); )*
    };
    (@reach) => { HostReach::Runtime };
    (@reach $reach:ident) => { $reach };
    (@consts [$($doc:tt)*] $id:literal, $name:literal) => {};
    (@consts [$($doc:tt)*] $id:literal, $name:literal, _, $nc:ident) => {
        $($doc)* pub const $nc: &str = $name;
    };
    (@consts [$($doc:tt)*] $id:literal, $name:literal, $idc:ident) => {
        $($doc)* pub const $idc: u16 = $id;
    };
    (@consts [$($doc:tt)*] $id:literal, $name:literal, $idc:ident, $nc:ident) => {
        $($doc)* pub const $idc: u16 = $id;
        $($doc)* pub const $nc: &str = $name;
    };
}

host_natives! {
    0 "stdin" (0) READ, NO_CAP;
    1 "stdout" (0) WRITE, NO_CAP;
    2 "stderr" (0) WRITE, NO_CAP;
    /// `io::open` (frozen row 3): on `TooManyOpenFiles` the runtime collects and
    /// tries once more, as for [`TCP_ACCEPT_ID`].
    3 "open" (2) READ_WRITE, OPEN => IO_OPEN_ID;
    4 "close" (1) WRITE_R, NO_CAP;
    5 "read" (2) READ, NO_CAP;
    6 "write" (2) WRITE, NO_CAP;
    7 "await_readable" (1) SUSPEND, NO_CAP;
    8 "await_writable" (1) SUSPEND, NO_CAP;
    9 "drive" (0) SUSPEND, NO_CAP;
    /// `from_bytes` (frozen row 10): native code makes a short ASCII result
    /// in place.
    10 "from_bytes" (1) TEXT, NO_CAP, LEAF => FROM_BYTES_ID;
    11 "to_bytes" (1) TEXT, NO_CAP, LEAF;
    12 "tcp_connect" (2) NET, NET_CAP;
    13 "tcp_connect_timeout" (3) NET, NET_CAP;
    14 "tcp_listen" (2) NET, NET_CAP;
    /// `tcp_accept` (frozen row 15).
    15 "tcp_accept" (1) NET, NO_CAP => TCP_ACCEPT_ID;
    16 "tcp_peer_addr" (1) NET, NO_CAP;
    17 "tcp_local_addr" (1) NET, NO_CAP;
    18 "tcp_set_nodelay" (2) NET, NO_CAP;
    19 "tcp_shutdown" (2) NET, NO_CAP;
    20 "udp_bind" (2) NET, NET_CAP;
    21 "udp_connect" (2) NET, NET_CAP;
    22 "udp_send_to" (4) NET, NET_CAP;
    23 "udp_recv_from" (2) NET, NO_CAP;
    24 "udp_local_port" (1) NET, NO_CAP;
    25 "fs_exists" (1) READ, READ_FS;
    26 "fs_is_file" (1) READ, READ_FS;
    27 "fs_is_dir" (1) READ, READ_FS;
    28 "fs_is_symlink" (1) READ, READ_FS;
    29 "fs_metadata" (1) READ, READ_FS;
    30 "fs_create_dir" (1) WRITE_R, WRITE_FS;
    31 "fs_create_dir_all" (1) WRITE_R, WRITE_FS;
    32 "fs_remove_file" (1) WRITE_R, WRITE_FS;
    33 "fs_remove_dir" (1) WRITE_R, WRITE_FS;
    34 "fs_remove_dir_all" (1) WRITE_R, WRITE_FS;
    35 "fs_rename" (2) WRITE_R, WRITE_FS;
    36 "fs_copy" (2) WRITE_R, COPY_FS;
    37 "fs_read_link" (1) READ, READ_FS;
    38 "fs_symlink" (2) WRITE_R, WRITE_FS;
    39 "fs_list_dir" (1) READ, READ_FS;
    40 "fs_realpath" (1) READ, READ_FS;
    41 "time_timestamp" (0) HOST_R, NO_CAP;
    42 "time_sleep_ms" (1) HOST_R, NO_CAP;
    43 "time_instant_now" (0) HOST_R, NO_CAP;
    44 "time_elapsed_nanos" (1) HOST_R, NO_CAP;
    45 "time_elapsed_millis" (1) HOST_R, NO_CAP;
    46 "time_period" (9) HOST_R, NO_CAP;
    47 "time_add" (2) HOST_R, NO_CAP;
    48 "time_sub" (2) HOST_R, NO_CAP;
    49 "time_period_add" (2) HOST_R, NO_CAP;
    50 "time_period_sub" (2) HOST_R, NO_CAP;
    51 "time_date" (0) HOST_R, NO_CAP;
    52 "time_date_from_period" (1) HOST_R, NO_CAP;
    53 "time_date_from_epoch_period" (1) HOST_R, NO_CAP;
    54 "time_epoch" (0) HOST_R, NO_CAP;
    55 "time_format" (2) HOST_R, NO_CAP;
    56 "time_parse" (2) HOST_R, NO_CAP;
    57 "env_args" (0) ENV, NO_CAP;
    58 "env_var" (1) ENV, ENV_CAP;
    59 "env_set_var" (2) ENV, ENV_CAP;
    60 "env_remove_var" (1) ENV, ENV_CAP;
    61 "env_cwd" (0) ENV, NO_CAP;
    62 "env_set_cwd" (1) ENV, ENV_CAP;
    63 "env_exit" (1) EXEC, EXIT_CAP;
    // Removed slot: `env::exec` (now the `process` module, ids 180–188). Kept so
    // later ids do not slide; nothing exports it and the runtime panics.
    64 "env_exec" (2) EXEC, Caps::NONE;
    65 "ord" (1) HOST_R, NO_CAP, LEAF;
    66 "char" (1) HOST_R, NO_CAP, LEAF;
    67 "hash_string" (1) HOST_R, NO_CAP => HASH_STRING_ID;
    68 "thread_spawn" (1) THREAD_R, NO_CAP => THREAD_SPAWN_ID;
    69 "thread_join" (1) THREAD_R, NO_CAP;
    70 "thread_detach" (1) THREAD_R, NO_CAP;
    71 "thread_channel" (0) THREAD_R, NO_CAP;
    72 "thread_send" (2) THREAD_R, NO_CAP;
    73 "thread_recv" (1) THREAD_R, NO_CAP;
    74 "thread_try_send" (2) THREAD_R, NO_CAP;
    75 "thread_try_recv" (1) THREAD_R, NO_CAP;
    76 "thread_close" (1) THREAD_R, NO_CAP;
    77 "thread_mutex" (1) THREAD_R, NO_CAP;
    78 "thread_with_lock" (2) THREAD_R, NO_CAP;
    79 "thread_lock" (1) THREAD_R, NO_CAP;
    80 "thread_try_lock" (1) THREAD_R, NO_CAP;
    81 "thread_unlock" (1) THREAD_R, NO_CAP;
    82 "thread_rwlock" (1) THREAD_R, NO_CAP;
    83 "thread_with_read" (2) THREAD_R, NO_CAP;
    84 "thread_with_write" (2) THREAD_R, NO_CAP;
    85 "thread_try_read" (2) THREAD_R, NO_CAP;
    86 "thread_try_write" (2) THREAD_R, NO_CAP;
    /// First packed-LA HostInvoke (`packed_dot`).
    87 "packed_dot" (3) PURE, NO_CAP => PACKED_DOT_ID;
    88 "packed_matmul" (3) PURE, NO_CAP => PACKED_MATMUL_ID;
    89 "packed_matrix_zip" (3) PURE, NO_CAP => PACKED_MATRIX_ZIP_ID;
    90 "packed_matrix_neg" (2) PURE, NO_CAP => PACKED_MATRIX_NEG_ID;
    /// Last packed-LA HostInvoke (`packed_vec_arith`).
    91 "packed_vec_arith" (3) PURE, NO_CAP => PACKED_VEC_ARITH_ID;
    92 "wait_ready" (0) SUSPEND, NO_CAP;
    93 "write_from" (3) WRITE_R, NO_CAP;
    /// `gc::root` (its id in the table above).
    94 "gc_root" (1) GC_R, NO_CAP => GC_ROOT_ID;
    95 "gc_unroot" (1) GC_R, NO_CAP;
    96 "gc_get" (1) GC_R, NO_CAP;
    97 "gc_weak" (1) GC_R, NO_CAP;
    98 "gc_upgrade" (1) GC_R, NO_CAP;
    99 "gc_heap_bytes" (0) GC_R, NO_CAP;
    100 "gc_collect" (0) GC_R, NO_CAP => _, GC_COLLECT_NATIVE;
    101 "gc_register_finalizer" (2) GC_R, NO_CAP => _, GC_REGISTER_FINALIZER_NATIVE;
    /// Frozen HostInvoke id for `math_sin` (first frozen prelude math).
    102 "math_sin" (1) PURE, NO_CAP, LEAF => MATH_SIN_ID;
    103 "math_cos" (1) PURE, NO_CAP, LEAF;
    104 "math_tan" (1) PURE, NO_CAP, LEAF;
    105 "math_sqrt" (1) PURE, NO_CAP, LEAF;
    106 "math_floor" (1) PURE, NO_CAP, LEAF;
    107 "math_ceil" (1) PURE, NO_CAP, LEAF;
    108 "math_exp" (1) PURE, NO_CAP, LEAF;
    109 "math_ln" (1) PURE, NO_CAP, LEAF;
    /// Frozen HostInvoke id for `math_pow` (last frozen prelude math).
    110 "math_pow" (2) PURE, NO_CAP, LEAF => MATH_POW_ID;
    111 "vec_with_capacity" (1) HEAP_R, NO_CAP, LEAF;
    112 "vec_capacity" (1) HEAP_R, NO_CAP, LEAF;
    113 "vec_reserve" (2) HEAP_R, NO_CAP, LEAF;
    114 "vec_clear" (1) HEAP_R, NO_CAP;
    115 "vec_pop" (1) HEAP_R, NO_CAP;
    116 "vec_insert" (3) HEAP_R, NO_CAP;
    117 "vec_remove" (2) HEAP_R, NO_CAP;
    118 "vec_from_array" (1) HEAP_R, NO_CAP;
    // Removed slots: `Stream.attach` / `Stream.park` (stream types implement
    // `io::Read` / `io::Write` / `io::Close` instead). Kept so later ids do
    // not slide; nothing exports them and the runtime panics.
    /// Frozen HostInvoke id for `stream_attach` (a panic stub).
    119 "stream_attach" (6) PARK_R, NO_CAP => STREAM_ATTACH_ID, STREAM_ATTACH_NATIVE;
    /// Frozen HostInvoke id for `stream_park` (a panic stub).
    120 "stream_park" (1) PARK_R, NO_CAP => STREAM_PARK_ID, STREAM_PARK_NATIVE;
    /// HostInvoke id for `clock_wall_nanos`.
    121 "clock_wall_nanos" (0) HOST, NO_CAP, LEAF => CLOCK_WALL_NANOS_ID, CLOCK_WALL_NANOS_NATIVE;
    /// HostInvoke id for `clock_mono_nanos`.
    122 "clock_mono_nanos" (0) HOST, NO_CAP, LEAF => CLOCK_MONO_NANOS_ID, CLOCK_MONO_NANOS_NATIVE;
    /// HostInvoke id for `clock_sleep_ms`.
    123 "clock_sleep_ms" (1) HOST, NO_CAP => CLOCK_SLEEP_MS_ID, CLOCK_SLEEP_MS_NATIVE;
    /// HostInvoke id for `result_unit_probe` (`Result<(), IoError>` pack helper).
    124 "result_unit_probe" (1) HOST_R, NO_CAP => RESULT_UNIT_PROBE_ID, RESULT_UNIT_PROBE_NATIVE;
    /// First HostInvoke id of the M1 `prelude::math` expansion (`math_atan`).
    125 "math_atan" (1) PURE, NO_CAP, LEAF => MATH_ATAN_ID;
    126 "math_atan2" (2) PURE, NO_CAP, LEAF;
    127 "math_asin" (1) PURE, NO_CAP, LEAF;
    128 "math_acos" (1) PURE, NO_CAP, LEAF;
    129 "math_log10" (1) PURE, NO_CAP, LEAF;
    130 "math_log2" (1) PURE, NO_CAP, LEAF;
    131 "math_cbrt" (1) PURE, NO_CAP, LEAF;
    132 "math_rem" (2) PURE, NO_CAP, LEAF;
    133 "math_sinh" (1) PURE, NO_CAP, LEAF;
    134 "math_cosh" (1) PURE, NO_CAP, LEAF;
    /// HostInvoke id for `math_tanh` (last M1 math native).
    135 "math_tanh" (1) PURE, NO_CAP, LEAF => MATH_TANH_ID;
    /// Compiler-only HostInvoke id for MIR saxpy-reduce packs (COI-286).
    136 "simd_axpy_reduce" (5) PURE, NO_CAP => SIMD_AXPY_REDUCE_ID, SIMD_AXPY_REDUCE_NATIVE;
    137 "thread_spawn_shared" (1) THREAD_R, NO_CAP => THREAD_SPAWN_SHARED_ID, THREAD_SPAWN_SHARED_NATIVE;
    138 "stream_fd" (1) PARK_R, NO_CAP => STREAM_FD_ID, STREAM_FD_NATIVE;
    /// First byte-offset `string` native (`string_byte_at`); the block runs
    /// through [`STRING_MATCH_AT_ID`] (archive minor 31).
    139 "string_byte_at" (2) TEXT_R, NO_CAP, LEAF => STRING_BYTE_AT_ID;
    140 "string_slice_bytes" (3) TEXT_R, NO_CAP, LEAF => STRING_SLICE_BYTES_ID;
    141 "string_find_from" (3) TEXT_R, NO_CAP, LEAF;
    142 "string_rfind" (2) TEXT_R, NO_CAP, LEAF;
    /// Last byte-offset `string` native (`string_match_at`).
    143 "string_match_at" (3) TEXT_R, NO_CAP, LEAF => STRING_MATCH_AT_ID;
    /// First task-scheduler native (`task_scope_open`); the block runs through
    /// [`TASK_YIELD_ID`] (archive minor 32). The runtime handles these itself
    /// (`HostOp::Task`): they can switch tasks.
    144 "task_scope_open" (0) SUSPEND, NO_CAP => TASK_SCOPE_OPEN_ID;
    145 "task_scope_close" (1) SUSPEND, NO_CAP;
    146 "task_scope_error" (1) SUSPEND, NO_CAP;
    147 "task_spawn" (2) SUSPEND, NO_CAP;
    148 "task_join" (1) SUSPEND, NO_CAP => TASK_JOIN_ID;
    149 "task_error" (1) SUSPEND, NO_CAP;
    150 "task_sleep" (1) SUSPEND, NO_CAP;
    /// Last task-scheduler native (`task_yield`).
    151 "task_yield" (0) SUSPEND, NO_CAP => TASK_YIELD_ID;
    /// Ends a `defer` cleanup pad: the runtime unwinder takes the frame back
    /// (archive minor 33, `HostOp::Unwind`). Compiler-emitted only.
    152 "unwind_resume" (0) PURE, NO_CAP => UNWIND_RESUME_ID, UNWIND_RESUME_NATIVE;
    /// First cancellation native (`task_cancel`); the block runs through
    /// [`TASK_SHIELD_EXIT_ID`] (archive minor 33). `HostOp::Task`, like the
    /// scheduler block.
    153 "task_cancel" (1) SUSPEND, NO_CAP => TASK_CANCEL_ID;
    154 "task_shield_enter" (0) SUSPEND, NO_CAP;
    /// Last cancellation native (`task_shield_exit`).
    155 "task_shield_exit" (0) SUSPEND, NO_CAP => TASK_SHIELD_EXIT_ID;
    /// First wait-condition native (`task_cond_new`); the block runs through
    /// [`TASK_COND_NOTIFY_ID`] (archive minor 34). `HostOp::Task`: a wait
    /// suspends the task until a notify (`task::channel`).
    156 "task_cond_new" (0) SUSPEND, NO_CAP => TASK_COND_NEW_ID;
    157 "task_cond_wait" (1) SUSPEND, NO_CAP => TASK_COND_WAIT_ID;
    /// Last wait-condition native (`task_cond_notify`).
    158 "task_cond_notify" (1) SUSPEND, NO_CAP => TASK_COND_NOTIFY_ID;
    /// A failed `requires` (archive minor 35). `HostOp::Task`: panics with the
    /// message plus the caller's location (the frame below), never returns.
    159 "contract_fail" (1) PURE, NO_CAP => CONTRACT_FAIL_ID, CONTRACT_FAIL_NATIVE;
    /// `ffi::read_ints(lib, ptr, count)` (archive minor 36): copy `count` C
    /// `int64_t`s from a pointer a native returned (an ovector, an out array).
    160 "ffi_read_ints" (3) FFI_R, NO_CAP => FFI_READ_INTS_ID, FFI_READ_INTS_NATIVE;
    /// `==` on an aggregate with `float` leaves, by its static shape
    /// (coil-lang#1253, archive minor 39). No longer emitted: such an `==`
    /// calls compiler-made glue (`codegen::eq_glue`). Kept for archives that
    /// still call it; a panic stub at the next major.
    161 "values_eq_shaped" (3) TEXT, NO_CAP => VALUES_EQ_SHAPED_ID, VALUES_EQ_SHAPED_NATIVE;
    /// `<` / `<=` / `>` / `>=` on `string`: `-1` / `0` / `1` by UTF-8 bytes
    /// (coil-stdlib#48, archive minor 41).
    162 "string_compare" (2) TEXT, NO_CAP, LEAF => STRING_COMPARE_ID, STRING_COMPARE_NATIVE;
    /// `black_box(x)` (archive minor 43): returns `x`, which the optimizer
    /// cannot see through. Its `HOST` effect keeps it from being folded at
    /// compile time, hoisted or removed.
    163 "black_box" (1) HOST, NO_CAP, LEAF => BLACK_BOX_ID, BLACK_BOX_NATIVE;
    /// `io::capture_begin()` / `io::capture_end()` (archive minor 44): keep
    /// this thread's stdout and stderr writes in memory instead of writing them,
    /// and hand them back as `(stdout, stderr)` strings.
    164 "io_capture_begin" (0) HOST, NO_CAP => IO_CAPTURE_BEGIN_ID, IO_CAPTURE_BEGIN_NATIVE;
    165 "io_capture_end" (0) HOST, NO_CAP => IO_CAPTURE_END_ID, IO_CAPTURE_END_NATIVE;
    /// `io::tty` (archive minor 47): terminal queries, raw mode, a timed read
    /// and resize notices on a stream. Ungated like `stdin` / `stdout`.
    166 "tty_is_tty" (1) HOST, NO_CAP => TTY_IS_TTY_ID, TTY_IS_TTY_NATIVE;
    167 "tty_size" (1) HOST, NO_CAP => _, TTY_SIZE_NATIVE;
    168 "tty_enter_raw" (3) HOST, NO_CAP => _, TTY_ENTER_RAW_NATIVE;
    169 "tty_leave_raw" (1) HOST, NO_CAP => _, TTY_LEAVE_RAW_NATIVE;
    170 "tty_is_raw" (1) HOST, NO_CAP => _, TTY_IS_RAW_NATIVE;
    171 "tty_read_timeout" (3) READ, NO_CAP => _, TTY_READ_TIMEOUT_NATIVE;
    172 "tty_resized" (0) HOST, NO_CAP => _, TTY_RESIZED_NATIVE;
    173 "tty_enable_vt" (1) HOST, NO_CAP => TTY_ENABLE_VT_ID, TTY_ENABLE_VT_NATIVE;
    /// `vec_extend_range(dst, src, from, to)` (archive minor 1, compiler
    /// rewrite only): append `src[from..to]` to `dst` and return `to`; the
    /// compiler has checked `0 <= from < to <= src.len()`. When `dst` is
    /// `src` it appends nothing and returns `from` (the loop runs scalar).
    174 "vec_extend_range" (4) HEAP_R, NO_CAP, LEAF => VEC_EXTEND_RANGE_ID, VEC_EXTEND_RANGE_NATIVE;
    /// `vec_fill(dst, v, n)` (archive minor 1, compiler rewrite only): push
    /// `v` onto `dst` `n` times (`n >= 1`); returns `0`.
    175 "vec_fill" (3) HEAP_R, NO_CAP, LEAF => VEC_FILL_ID, VEC_FILL_NATIVE;
    /// `from_bytes` of a buffer the compiler proved dead after the call (archive
    /// 6.4): the string takes the buffer's bytes. Never named in source; the
    /// compiler swaps it in for `from_bytes`.
    176 "from_bytes_take" (1) TEXT, NO_CAP, LEAF => FROM_BYTES_TAKE_ID, FROM_BYTES_TAKE_NATIVE;
    /// HostInvoke ids around a `region { ... }` block (escape step 5, archive
    /// 6.2): enter starts a fresh nursery for the block, exit collects it.
    /// Never named in source; the compiler emits them for `region`.
    177 "gc_region_enter" (0) GC_R, NO_CAP => GC_REGION_ENTER_ID, GC_REGION_ENTER_NATIVE;
    178 "gc_region_exit" (0) GC_R, NO_CAP => GC_REGION_EXIT_ID, GC_REGION_EXIT_NATIVE;
    /// `symbol::next_id()` (archive 6.9): the next value of one process-wide
    /// atomic counter. Its `HOST` effect keeps it from being folded at compile
    /// time, hoisted or removed.
    179 "symbol_next_id" (0) HOST, NO_CAP, LEAF => SYMBOL_NEXT_ID_ID, SYMBOL_NEXT_ID_NATIVE;
    /// The embedded `process` module's natives (archive 6.10, ids 180–188):
    /// spawn a program, take its pipes as streams, wait, kill, signal. Only
    /// `process_spawn` needs a grant (`--allow-exec`); the rest act on a child
    /// it started.
    180 "process_spawn" (6) EXEC, EXEC_CAP => PROCESS_SPAWN_ID, PROCESS_SPAWN_NATIVE;
    181 "process_take_pipe" (2) HOST_R, NO_CAP => _, PROCESS_TAKE_PIPE_NATIVE;
    182 "process_wait" (1) EXEC, NO_CAP => _, PROCESS_WAIT_NATIVE;
    183 "process_try_wait" (1) EXEC, NO_CAP => _, PROCESS_TRY_WAIT_NATIVE;
    184 "process_output" (1) EXEC, NO_CAP => _, PROCESS_OUTPUT_NATIVE;
    185 "process_kill" (1) EXEC, NO_CAP => _, PROCESS_KILL_NATIVE;
    186 "process_signal" (2) EXEC, NO_CAP => _, PROCESS_SIGNAL_NATIVE;
    187 "process_pid" (1) HOST, NO_CAP => _, PROCESS_PID_NATIVE;
    188 "process_release" (1) HOST, NO_CAP => PROCESS_RELEASE_ID, PROCESS_RELEASE_NATIVE;
    /// Closes a generator a `for` loop leaves early (archive 6.14,
    /// `HostOp::Task`): runs its armed `defer`s. Compiler-emitted only.
    189 "coro_close" (1) SUSPEND, NO_CAP => CORO_CLOSE_ID, CORO_CLOSE_NATIVE;
    /// `entropy::bytes(n)` (archive 6.15): `n` fresh bytes from the OS CSPRNG.
    /// No capability: like the clock, it reads host state and touches nothing.
    190 "entropy_bytes" (1) HOST_ALLOC, NO_CAP => ENTROPY_BYTES_ID, ENTROPY_BYTES_NATIVE;
    /// The key index natives (archive 6.19, `key_index::*`): an
    /// insertion-ordered hash index over parallel `Vec`s that any collection
    /// keyed by a `Hash + Eq` type builds on. See
    /// `docs/internals/key-index.md`.
    191 "key_index_table" (1) TEXT_R, NO_CAP => KEY_INDEX_TABLE_ID, KEY_INDEX_TABLE_NATIVE;
    192 "key_index_probe" (4) HOST_R, NO_CAP => _, KEY_INDEX_PROBE_NATIVE;
    193 "key_index_insert" (4) HEAP_R, NO_CAP => KEY_INDEX_INSERT_ID, KEY_INDEX_INSERT_NATIVE;
    194 "key_index_remove" (4) HEAP_R, NO_CAP => KEY_INDEX_REMOVE_ID, KEY_INDEX_REMOVE_NATIVE;
    195 "key_index_compact" (3) HEAP_R, NO_CAP => KEY_INDEX_COMPACT_ID, KEY_INDEX_COMPACT_NATIVE;
    196 "key_index_retain" (2) HEAP_R, NO_CAP => _, KEY_INDEX_RETAIN_NATIVE;
    197 "key_index_clear" (3) HEAP_R, NO_CAP => KEY_INDEX_CLEAR_ID, KEY_INDEX_CLEAR_NATIVE;
    /// `key_index::find(table, hashes, keys, h, k, mode)`: the slot whose key
    /// equals `k` by `mode` (one of the `KEY_EQ_*` below), or `-1`.
    198 "key_index_find" (6) HOST_R, NO_CAP => KEY_INDEX_FIND_ID, KEY_INDEX_FIND_NATIVE;
    /// `key_index::eq_mode(k)`: how `find` may compare keys of `k`'s type. The
    /// compiler folds it to a constant in every body it plans; the native
    /// answers [`KEY_EQ_COIL`].
    199 "key_index_eq_mode" (1) PURE, NO_CAP => KEY_INDEX_EQ_MODE_ID, KEY_INDEX_EQ_MODE_NATIVE;
    /// `prelude::thread::lock_acquire`, the first lock primitive (archive 6.21).
    200 "lock_acquire" (1) THREAD_R, NO_CAP => LOCK_ACQUIRE_ID;
    201 "lock_release" (1) THREAD_R, NO_CAP;
    202 "lock_load" (1) THREAD_R, NO_CAP;
    203 "lock_store" (2) THREAD_R, NO_CAP;
    204 "rw_acquire_read" (1) THREAD_R, NO_CAP;
    205 "rw_acquire_write" (1) THREAD_R, NO_CAP;
    206 "rw_try_read" (1) THREAD_R, NO_CAP;
    207 "rw_try_write" (1) THREAD_R, NO_CAP;
    208 "rw_release_read" (1) THREAD_R, NO_CAP;
    209 "rw_release_write" (1) THREAD_R, NO_CAP;
    210 "rw_load" (1) THREAD_R, NO_CAP;
    /// `prelude::thread::rw_store`, the last lock primitive.
    211 "rw_store" (2) THREAD_R, NO_CAP => RW_STORE_ID;
    /// `vec_drain(v, from, to)` (archive 7 minor 3, compiler lowering only):
    /// drop elements `from..to` of array `v`, the ones after them moving down;
    /// the compiler has checked `0 <= from <= to <= v.len()`. Any array form,
    /// a lane array's included: lane code's `pop` and `remove` take the element
    /// out with it.
    212 "vec_drain" (3) HEAP_R, NO_CAP => VEC_DRAIN_ID, VEC_DRAIN_NATIVE;
    /// `vec_rotate_in(v, i)` (archive 7 minor 3, compiler lowering only): move
    /// the last element of array `v` to `i`, elements `i..` moving up one; the
    /// compiler has checked `0 <= i < v.len()`. Any array form: lane code's
    /// `insert` pushes and then rotates the element in.
    213 "vec_rotate_in" (2) HEAP_R, NO_CAP => VEC_ROTATE_IN_ID, VEC_ROTATE_IN_NATIVE;
    /// Restores the snapshot at a constant-pool index (archive 7 minor 4,
    /// `HostOp::Restore`): an AOT executable's native `__start` runs it where
    /// the startup restored a snapshot. Compiler-emitted only.
    214 "startup_restore" (1) SUSPEND, NO_CAP => STARTUP_RESTORE_ID, STARTUP_RESTORE_NATIVE;
    /// `vec_stamp(v, kind)` (MIR section format 19, compiler lowering
    /// only): stamp array `v`'s element kind (`WORD_SCALAR` or
    /// `WORD_POINTER`), as a shared generic body does for an array of a type
    /// parameter it makes, from its `kinds` word (reference counts plan
    /// step 2).
    215 "vec_stamp" (2) HEAP_R, NO_CAP => VEC_STAMP_ID, VEC_STAMP_NATIVE;
    /// `thread_par_room()` (archive 8 minor 12, auto-par only): whether the
    /// worker pool has a worker free for one more job. A fork-join site
    /// asks before it spawns and runs its work on this thread when none is
    /// (a forked loop called from inside another runs sequentially once
    /// the outer one fills the pool).
    216 "thread_par_room" (0) THREAD_R, NO_CAP => THREAD_PAR_ROOM_ID, THREAD_PAR_ROOM_NATIVE;
    /// The map table natives (archive 8.16, `key_index::map_*`): one word
    /// array of `{hash, slot}` cells plus each slot's cell, indexing keys a
    /// collection keeps by slot. Native code runs `map_find`, `map_upsert`,
    /// `map_live` and `map_len` in place. See `docs/internals/key-index.md`.
    217 "map_table" (1) TEXT_R, NO_CAP => MAP_TABLE_ID, MAP_TABLE_NATIVE;
    218 "map_find" (5) HOST_R, NO_CAP => MAP_FIND_ID, MAP_FIND_NATIVE;
    219 "map_upsert" (5) HEAP_R, NO_CAP => MAP_UPSERT_ID, MAP_UPSERT_NATIVE;
    220 "map_probe" (3) HOST_R, NO_CAP => MAP_PROBE_ID, MAP_PROBE_NATIVE;
    221 "map_add" (2) HEAP_R, NO_CAP => MAP_ADD_ID, MAP_ADD_NATIVE;
    222 "map_live" (2) HOST_R, NO_CAP => MAP_LIVE_ID, MAP_LIVE_NATIVE;
    223 "map_len" (1) HOST_R, NO_CAP => MAP_LEN_ID, MAP_LEN_NATIVE;
    224 "map_remove" (2) HEAP_R, NO_CAP => MAP_REMOVE_ID, MAP_REMOVE_NATIVE;
    225 "map_compact" (1) HEAP_R, NO_CAP => MAP_COMPACT_ID, MAP_COMPACT_NATIVE;
    226 "map_clear" (1) HEAP_R, NO_CAP => MAP_CLEAR_ID, MAP_CLEAR_NATIVE;
    /// The map object natives (archive 8.19): `map_put` takes a map object,
    /// a class instance whose fields 0, 1 and 2 are its table, its keys and
    /// its values, and finds or adds a key and stores its value in one call,
    /// making each field it writes unique itself. `map_word_mode` is a
    /// value type's word shape, which the compiler folds as it folds
    /// `key_index_eq_mode`. See `docs/internals/key-index.md`, "Map objects".
    227 "map_put" (7) HEAP_R, NO_CAP => MAP_PUT_ID, MAP_PUT_NATIVE;
    228 "map_word_mode" (1) PURE, NO_CAP => MAP_WORD_MODE_ID, MAP_WORD_MODE_NATIVE;
    /// `prelude::thread::freeze(v)` (archive 8.21), behind
    /// `thread::Shared::new`: `v`'s graph copied once into the process-wide
    /// frozen arena, immortal and shared, which every thread reads in place.
    /// See `docs/internals/send-sync.md`, "Shared".
    229 "thread_freeze" (1) THREAD_R, NO_CAP => THREAD_FREEZE_ID, THREAD_FREEZE_NATIVE;
    /// `prelude::ffi::f32_bits(v)` (archive 8.24), behind
    /// `ffi::types::Float32Buf::set`: `v` rounded to a C `float`, as the
    /// `int` of its 32 bits (`0..2^32`).
    230 "ffi_f32_bits" (1) PURE, NO_CAP, LEAF => FFI_F32_BITS_ID, FFI_F32_BITS_NATIVE;
    /// `prelude::ffi::f32_from_bits(b)`: the C `float` of the low 32 bits of
    /// `b`, widened exactly to a `float` (`Float32Buf::get`).
    231 "ffi_f32_from_bits" (1) PURE, NO_CAP, LEAF => FFI_F32_FROM_BITS_ID, FFI_F32_FROM_BITS_NATIVE;
    /// An `#[owned]` extern's `string` result (archive 8.25): the C string
    /// at `ptr` copied into a new string (invalid UTF-8 replaced), then
    /// `ptr` freed with the C function at `free` (`free(ptr)` when `free`
    /// is `0`). A null `ptr` is returned as is and nothing is freed.
    232 "ffi_take_c_string" (2) FFI_R, NO_CAP => FFI_TAKE_C_STRING_ID, FFI_TAKE_C_STRING_NATIVE;
    /// `thread::Atomic` (archive 8.32): an `int` cell every thread reads
    /// and writes in place, sequentially consistent. The cell lives in a
    /// `Mutex<int>` handle's shared inner.
    /// `prelude::thread::atomic_new(v)`: a new cell holding `v`.
    233 "thread_atomic_new" (1) THREAD_R, NO_CAP, LEAF => THREAD_ATOMIC_NEW_ID, THREAD_ATOMIC_NEW_NATIVE;
    /// `atomic_load(c)`: the cell's value.
    234 "thread_atomic_load" (1) THREAD_R, NO_CAP, LEAF => THREAD_ATOMIC_LOAD_ID, THREAD_ATOMIC_LOAD_NATIVE;
    /// `atomic_store(c, v)`: make `v` the cell's value.
    235 "thread_atomic_store" (2) THREAD_R, NO_CAP, LEAF => THREAD_ATOMIC_STORE_ID, THREAD_ATOMIC_STORE_NATIVE;
    /// `atomic_add(c, v)`: add `v` (wrapping), returning the value before.
    236 "thread_atomic_add" (2) THREAD_R, NO_CAP, LEAF => THREAD_ATOMIC_ADD_ID, THREAD_ATOMIC_ADD_NATIVE;
    /// `atomic_swap(c, v)`: make `v` the value, returning the value before.
    237 "thread_atomic_swap" (2) THREAD_R, NO_CAP, LEAF => THREAD_ATOMIC_SWAP_ID, THREAD_ATOMIC_SWAP_NATIVE;
    /// `atomic_cas(c, expected, new)`: store `new` if the value is
    /// `expected`; returns the value seen, so it succeeded when that is
    /// `expected`.
    238 "thread_atomic_cas" (3) THREAD_R, NO_CAP, LEAF => THREAD_ATOMIC_CAS_ID, THREAD_ATOMIC_CAS_NATIVE;
    /// `thread::SharedBuffer<T>` (archive 8.33): `int`, `float` or `byte`
    /// elements every thread reads and writes in place, each a relaxed
    /// atomic load or store, in the cells of a `Mutex<int>` handle.
    /// Each takes the element kind last
    /// (`0` int, `1` float, `2` byte); the prelude checks indices first.
    /// `buffer_new(n, kind)`: `n` zeroed elements.
    239 "thread_buffer_new" (2) THREAD_R, NO_CAP, LEAF => THREAD_BUFFER_NEW_ID, THREAD_BUFFER_NEW_NATIVE;
    /// `buffer_get(b, i, kind)`: element `i`.
    240 "thread_buffer_get" (3) THREAD_R, NO_CAP, LEAF => THREAD_BUFFER_GET_ID, THREAD_BUFFER_GET_NATIVE;
    /// `buffer_set(b, i, v, kind)`: store `v` at element `i`.
    241 "thread_buffer_set" (4) THREAD_R, NO_CAP, LEAF => THREAD_BUFFER_SET_ID, THREAD_BUFFER_SET_NATIVE;
    /// `buffer_fill(b, n, v, kind)`: `v` in each of the first `n` elements.
    242 "thread_buffer_fill" (4) THREAD_R, NO_CAP, LEAF => THREAD_BUFFER_FILL_ID, THREAD_BUFFER_FILL_NATIVE;
    /// `buffer_to_vec(b, n, kind)`: a new `Vec` of the first `n` elements.
    243 "thread_buffer_to_vec" (3) THREAD_R, NO_CAP, LEAF => THREAD_BUFFER_TO_VEC_ID, THREAD_BUFFER_TO_VEC_NATIVE;
    /// `buffer_copy_from(b, src, at, kind)`: `src`'s elements from `at` on.
    244 "thread_buffer_copy_from" (4) THREAD_R, NO_CAP, LEAF => THREAD_BUFFER_COPY_FROM_ID, THREAD_BUFFER_COPY_FROM_NATIVE;
    /// `string_keep(s)` (archive 8.36): `s` as a place that keeps it stores
    /// it, a copy when `s` is a view pinning a much larger buffer. Never
    /// named in source: the compiler wraps a `string` it stores in a field,
    /// an element, a capture or a static.
    245 "string_keep" (1) TEXT, NO_CAP, LEAF => STRING_KEEP_ID, STRING_KEEP_NATIVE;
    /// `hash_combine(acc, h)` (archive 8.38): the running hash `acc` of a
    /// tuple, record or derived `Hash` with the next part's hash `h` mixed
    /// in, under the process's hash seed, in
    /// `0..2^53`. Never folded at compile time: it differs from run to run.
    246 "hash_combine" (2) HOST, NO_CAP, LEAF => HASH_COMBINE_ID, HASH_COMBINE_NATIVE;
    /// `gc::set_auto_collect(on)` (archive 8.42): whether allocation
    /// pressure runs the cycle collector on the calling thread's heap
    /// (`Heap::set_auto_cycles`); returns the setting it replaced.
    247 "gc_set_auto_collect" (1) GC_R, NO_CAP => GC_SET_AUTO_COLLECT_ID, GC_SET_AUTO_COLLECT_NATIVE;
    /// `realtime_enter(name)` (archive 8.43): a `#[realtime]` function's
    /// entry. The calling thread's heap starts
    /// watching what the call does; the result is the token its
    /// `realtime_exit` takes. Never named in source.
    248 "realtime_enter" (1) HOST, NO_CAP => REALTIME_ENTER_ID, REALTIME_ENTER_NATIVE;
    /// `realtime_exit(token)` (archive 8.43): the function's `defer`
    /// reports what the call allocated, freed, grew, collected or blocked
    /// on, once per function and kind.
    249 "realtime_exit" (1) HOST, NO_CAP => REALTIME_EXIT_ID, REALTIME_EXIT_NATIVE;
    /// `signal_on(sig, handler)` (archive 8.45): run `handler(sig)` on the
    /// runtime's signal thread each time `sig` arrives.
    /// The handler's result is the action:
    /// `SIGNAL_ACTION_CONTINUE`, `SIGNAL_ACTION_DEFAULT` or an exit code.
    /// Returns the handler's token, or a negative `SIGNAL_FAIL_*`.
    250 "signal_on" (2) THREAD_R, NO_CAP => SIGNAL_ON_ID, SIGNAL_ON_NATIVE;
    /// `signal_remove(token)` (archive 8.45): drop a handler; the signal's
    /// earlier disposition is back once its last handler is gone.
    251 "signal_remove" (1) HOST, NO_CAP => SIGNAL_REMOVE_ID, SIGNAL_REMOVE_NATIVE;
    /// `signal_stopping()` (archive 8.45): whether a handler asked the
    /// program to stop and it is unwinding.
    252 "signal_stopping" (0) HOST, NO_CAP => SIGNAL_STOPPING_ID, SIGNAL_STOPPING_NATIVE;
    /// `signal_number(kind)` (archive 8.45): this platform's number for the
    /// `signal::Signal` variant at index `kind` (`Interrupt` 0 to
    /// `Continue` 10), or -1 when it has none.
    253 "signal_number" (1) HOST, NO_CAP, LEAF => SIGNAL_NUMBER_ID, SIGNAL_NUMBER_NATIVE;
    /// `signal_disposition(sig, ignore)` (archive 8.46): drop every
    /// handler of `sig`, then have the OS ignore it (`ignore` true) or give
    /// it its default action. 0, or a negative `SIGNAL_FAIL_*`.
    254 "signal_disposition" (2) HOST, NO_CAP => SIGNAL_DISPOSITION_ID, SIGNAL_DISPOSITION_NATIVE;
    /// `thread::send(tx, v)` of a number (`int`, `float`, `bool`; archive
    /// 8.48): `v` crosses as its word. The generic natives tell an object
    /// from a number by its address alone, which an `int` can equal
    /// (#3245); the compiler calls these twins wherever the value's type is
    /// a number. Never named in source.
    255 "thread_send_word" (2) THREAD_R, NO_CAP => THREAD_SEND_WORD_ID, THREAD_SEND_WORD_NATIVE;
    /// `thread::try_send(tx, v)` of a number (archive 8.48).
    256 "thread_try_send_word" (2) THREAD_R, NO_CAP => THREAD_TRY_SEND_WORD_ID, THREAD_TRY_SEND_WORD_NATIVE;
    /// `thread::mutex(v)` of a number (archive 8.48).
    257 "thread_mutex_word" (1) THREAD_R, NO_CAP => THREAD_MUTEX_WORD_ID, THREAD_MUTEX_WORD_NATIVE;
    /// `thread::rwlock(v)` of a number (archive 8.48).
    258 "thread_rwlock_word" (1) THREAD_R, NO_CAP => THREAD_RWLOCK_WORD_ID, THREAD_RWLOCK_WORD_NATIVE;
    /// `prelude::thread::lock_store(m, v)` of a number (archive 8.48).
    259 "lock_store_word" (2) THREAD_R, NO_CAP => LOCK_STORE_WORD_ID, LOCK_STORE_WORD_NATIVE;
    /// `prelude::thread::rw_store(l, v)` of a number (archive 8.48).
    260 "rw_store_word" (2) THREAD_R, NO_CAP => RW_STORE_WORD_ID, RW_STORE_WORD_NATIVE;
    /// `prelude::num::sqrt(x)` (archive 8.54, #3275): the correctly
    /// rounded square root of a `float`. Native code and wasm lower it to
    /// the hardware instruction; coil-stdlib's `math::sqrt` calls it.
    261 "num_sqrt" (1) PURE, NO_CAP, LEAF => NUM_SQRT_ID, NUM_SQRT_NATIVE;
    /// `prelude::num::wrapping_add(a, b)` (archive 8.54): `a + b` modulo
    /// 2^64, one `add` in native code (`arith::Wrapping for int`).
    262 "num_wrapping_add" (2) PURE, NO_CAP, LEAF => NUM_WRAPPING_ADD_ID, NUM_WRAPPING_ADD_NATIVE;
    /// `prelude::num::wrapping_sub(a, b)` (archive 8.54): `a - b` modulo 2^64.
    263 "num_wrapping_sub" (2) PURE, NO_CAP, LEAF => NUM_WRAPPING_SUB_ID, NUM_WRAPPING_SUB_NATIVE;
    /// `prelude::num::wrapping_mul(a, b)` (archive 8.54): `a * b` modulo 2^64.
    264 "num_wrapping_mul" (2) PURE, NO_CAP, LEAF => NUM_WRAPPING_MUL_ID, NUM_WRAPPING_MUL_NATIVE;
    /// `prelude::num::wrapping_neg(a)` (archive 8.54): `-a` modulo 2^64.
    265 "num_wrapping_neg" (1) PURE, NO_CAP, LEAF => NUM_WRAPPING_NEG_ID, NUM_WRAPPING_NEG_NATIVE;
    /// `prelude::num::mul_fits(a, b)` (archive 8.54): whether `a * b` fits
    /// an `int` (the overflow flag of one multiply in native code), for
    /// `arith`'s checked, saturating and overflowing forms.
    266 "num_mul_fits" (2) PURE, NO_CAP, LEAF => NUM_MUL_FITS_ID, NUM_MUL_FITS_NATIVE;
    /// `io::wait_fd(fd, timeout_ms)` (archive 8.55): wait until the OS
    /// descriptor `fd` (a socket on Windows) has input, as `wait_readable`
    /// waits for a `Stream`: a task parks, a lone thread blocks, a `signal`
    /// stop ends the wait. `Err(TimedOut)` after `timeout_ms` (negative:
    /// no limit). For descriptors a program opened through `extern "c"`.
    267 "io_wait_fd" (2) SUSPEND, NO_CAP => IO_WAIT_FD_ID, IO_WAIT_FD_NATIVE;
    /// `io::wait_handle(handle, timeout_ms)` (archive 8.55): wait until
    /// the Windows waitable `HANDLE` (an event, a change notification) is
    /// signalled; on Unix a descriptor, as `io::wait_fd`.
    268 "io_wait_handle" (2) SUSPEND, NO_CAP => IO_WAIT_HANDLE_ID, IO_WAIT_HANDLE_NATIVE;
    /// `string_concat(a, b)` (archive 8.60): `a + b`, `string`'s `Add`.
    /// Appends `b` in place when `a` ends at its shared buffer's tail, so a
    /// `s = s + x` loop is linear. Never named in source: the compiler
    /// lowers string `+` to it.
    269 "string_concat" (2) TEXT, NO_CAP, LEAF => STRING_CONCAT_ID, STRING_CONCAT_NATIVE;
    /// `mem::raw::load8(addr)` (archive 8.61): the byte at address `addr`,
    /// zero-extended. Raw memory (`docs/internals/memory-strategy.md`,
    /// step 1) is what a memory strategy written in Coil reads and writes
    /// headers with; native code lowers each op to its instruction. A
    /// module that names `mem::raw` needs `--allow-memory`.
    270 "mem_load8" (1) HOST, NO_CAP, LEAF => MEM_LOAD8_ID, MEM_LOAD8_NATIVE;
    /// `mem::raw::load16(addr)` (archive 8.61): two bytes, zero-extended.
    271 "mem_load16" (1) HOST, NO_CAP, LEAF => MEM_LOAD16_ID, MEM_LOAD16_NATIVE;
    /// `mem::raw::load32(addr)` (archive 8.61): four bytes, zero-extended.
    272 "mem_load32" (1) HOST, NO_CAP, LEAF => MEM_LOAD32_ID, MEM_LOAD32_NATIVE;
    /// `mem::raw::load64(addr)` (archive 8.61): the word at `addr`.
    273 "mem_load64" (1) HOST, NO_CAP, LEAF => MEM_LOAD64_ID, MEM_LOAD64_NATIVE;
    /// `mem::raw::store8(addr, v)` (archive 8.61): the low byte of `v`.
    274 "mem_store8" (2) RAW_WRITE, NO_CAP, LEAF => MEM_STORE8_ID, MEM_STORE8_NATIVE;
    /// `mem::raw::store16(addr, v)` (archive 8.61): the low two bytes.
    275 "mem_store16" (2) RAW_WRITE, NO_CAP, LEAF => MEM_STORE16_ID, MEM_STORE16_NATIVE;
    /// `mem::raw::store32(addr, v)` (archive 8.61): the low four bytes.
    276 "mem_store32" (2) RAW_WRITE, NO_CAP, LEAF => MEM_STORE32_ID, MEM_STORE32_NATIVE;
    /// `mem::raw::store64(addr, v)` (archive 8.61): the word.
    277 "mem_store64" (2) RAW_WRITE, NO_CAP, LEAF => MEM_STORE64_ID, MEM_STORE64_NATIVE;
    /// `mem::raw::cas64(addr, expected, new)` (archive 8.61): a
    /// sequentially consistent compare-and-swap of the word at `addr`; the
    /// word before (equal to `expected` when the swap happened).
    278 "mem_cas64" (3) RAW_WRITE, NO_CAP, LEAF => MEM_CAS64_ID, MEM_CAS64_NATIVE;
    /// `mem::raw::fetch_add64(addr, delta)` (archive 8.61): a sequentially
    /// consistent add, wrapping; the word before.
    279 "mem_fetch_add64" (2) RAW_WRITE, NO_CAP, LEAF => MEM_FETCH_ADD64_ID, MEM_FETCH_ADD64_NATIVE;
    /// `mem::raw::copy(dst, src, n)` (archive 8.61): `n` bytes from `src`
    /// to `dst`; the ranges may overlap (`memmove`).
    280 "mem_copy" (3) RAW_WRITE, NO_CAP, LEAF => MEM_COPY_ID, MEM_COPY_NATIVE;
    /// `mem::raw::heap()` (archive 8.62): the address of the running
    /// thread's heap, `0` where none runs Coil code. A strategy's hooks
    /// read its span and its counts' state through it
    /// (`docs/internals/memory-strategy.md`, step 3).
    281 "mem_heap" (0) HOST, NO_CAP, LEAF => MEM_HEAP_ID, MEM_HEAP_NATIVE;
    /// `mem::raw::shares()` (archive 8.62): whether objects of one heap may
    /// be named from another's (the program starts threads). Native code
    /// makes it a constant of the program.
    282 "mem_shares" (0) HOST, NO_CAP, LEAF => MEM_SHARES_ID, MEM_SHARES_NATIVE;
    /// `mem::counting::count_shared(word, dec)` (archive 8.62): the
    /// counting strategy's slow path for an object another heap may name,
    /// counted atomically; a last owner goes to its own heap. `dec` 0
    /// gains an owner, 1 loses one.
    283 "mem_count_shared" (2) HEAP_R, NO_CAP => MEM_COUNT_SHARED_ID, MEM_COUNT_SHARED_NATIVE;
    /// `mem::counting::release_last(word)` (archive 8.62): the counting
    /// strategy's slow path for an object's last owner: it is released
    /// (a `drop` it owes runs at the next safepoint).
    284 "mem_release_last" (1) HEAP_R, NO_CAP => MEM_RELEASE_LAST_ID, MEM_RELEASE_LAST_NATIVE;
    /// `mem::counting::counters()` (archive 8.63): the address of the
    /// running heap's allocation counters (`common::memory_layout`'s
    /// `COUNTS_*`), `0` where none runs Coil code. The `alloc` hook reads
    /// its gate and adds what it allocates there.
    285 "mem_counters" (0) HOST, NO_CAP, LEAF => MEM_COUNTERS_ID, MEM_COUNTERS_NATIVE;
    /// `mem::counting::bumps()` (archive 8.63): the address of the running
    /// heap's nursery cursors, one per young size class (`BUMP_*`).
    286 "mem_bumps" (0) HOST, NO_CAP, LEAF => MEM_BUMPS_ID, MEM_BUMPS_NATIVE;
    /// `mem::raw::layout(which)` (archive 8.64): the running runtime's
    /// value of layout entry `which` (`common::memory_layout`'s indices: a
    /// header's or heap's byte offsets, its flags), so code compiled by
    /// one build reads the layout of the build that runs it. Native code
    /// makes it a constant.
    287 "mem_layout" (1) PURE, NO_CAP, LEAF => MEM_LAYOUT_ID, MEM_LAYOUT_NATIVE;
    /// `mem::region::enter()` (archive 8.66): open a region
    /// (`docs/internals/memory-strategy.md`, step 4c); the code of a
    /// `#[memory(Arena)] region { }` allocates in chunks of its own until
    /// the matching `exit`.
    288 "mem_region_enter" (0) HEAP_R, NO_CAP => MEM_REGION_ENTER_ID, MEM_REGION_ENTER_NATIVE;
    /// `mem::region::exit()` (archive 8.66): close the open region: what
    /// its objects hold of the heap is released and its chunks go.
    289 "mem_region_exit" (0) HEAP_R, NO_CAP => MEM_REGION_EXIT_ID, MEM_REGION_EXIT_NATIVE;
    /// `mem::region::refill(class, size)` (archive 8.66): a slot of
    /// nursery class `class` in a fresh chunk of the open region, which
    /// its cursor now bumps past; `0` when no region is open.
    290 "mem_region_refill" (2) HEAP_R, NO_CAP => MEM_REGION_REFILL_ID, MEM_REGION_REFILL_NATIVE;
    /// `mem::os::map(len)` (archive 8.68): `len` bytes of zeroed,
    /// readable and writable OS memory, page aligned; `0` when there is
    /// none. The pages every memory strategy gets its memory from
    /// (`docs/internals/memory-in-coil.md`, step 7); an embedding's chunk
    /// allocator maps them when it set one.
    291 "mem_os_map" (1) RAW_WRITE, NO_CAP, LEAF => MEM_OS_MAP_ID, MEM_OS_MAP_NATIVE;
    /// `mem::os::unmap(addr, len)` (archive 8.68): give back what `map`
    /// gave, with the same length.
    292 "mem_os_unmap" (2) RAW_WRITE, NO_CAP, LEAF => MEM_OS_UNMAP_ID, MEM_OS_UNMAP_NATIVE;
    /// `mem::os::release(addr, len)` (archive 8.68): give the pages of a
    /// mapped range back but keep the range; it reads as zeros after.
    293 "mem_os_release" (2) RAW_WRITE, NO_CAP, LEAF => MEM_OS_RELEASE_ID, MEM_OS_RELEASE_NATIVE;
    /// `mem::os::protect(addr, len, access)` (archive 8.68): set the
    /// access of mapped pages (`0` none, `1` read, `2` read and write);
    /// whether it was done (not under an embedding's allocator, nor on
    /// wasm).
    294 "mem_os_protect" (3) RAW_WRITE, NO_CAP, LEAF => MEM_OS_PROTECT_ID, MEM_OS_PROTECT_NATIVE;
    /// `mem::os::page_size()` (archive 8.68): the OS's page size.
    295 "mem_os_page_size" (0) PURE, NO_CAP, LEAF => MEM_OS_PAGE_SIZE_ID, MEM_OS_PAGE_SIZE_NATIVE;
    /// `mem::counting::release_word(word, typed)` (archive 8.69): the
    /// runtime's release of `word`'s object, for what a strategy's Coil
    /// release does not free itself (`docs/internals/memory-in-coil.md`,
    /// step 8): `typed` 0 loses an owner of any word, 1 takes the last
    /// owner of a typed object word (a slot start whose count read 1).
    296 "mem_release_word" (2) HEAP_R, NO_CAP => MEM_RELEASE_WORD_ID, MEM_RELEASE_WORD_NATIVE;
    /// `mem::counting::release_tree(word)` (archive 8.69): release the
    /// young enum `word` names, whose last owner let go, and each enum its
    /// words held the last owner of: native code calls the strategy's
    /// `tree` hook, compiled out of line; elsewhere the runtime releases
    /// it as `release_word(word, 1)` does.
    297 "mem_release_tree" (1) HEAP_R, NO_CAP => MEM_RELEASE_TREE_ID, MEM_RELEASE_TREE_NATIVE;
    298 "mem_host_available" (0) RAW_WRITE, NO_CAP, LEAF => MEM_HOST_AVAILABLE_ID, MEM_HOST_AVAILABLE_NATIVE;
    299 "mem_host_alloc" (1) RAW_WRITE, NO_CAP, LEAF => MEM_HOST_ALLOC_ID, MEM_HOST_ALLOC_NATIVE;
    300 "mem_host_resize" (3) RAW_WRITE, NO_CAP, LEAF => MEM_HOST_RESIZE_ID, MEM_HOST_RESIZE_NATIVE;
    301 "mem_host_free" (2) RAW_WRITE, NO_CAP, LEAF => MEM_HOST_FREE_ID, MEM_HOST_FREE_NATIVE;
    /// `task::next_frame()` (archive 9.1, #3516): in a wasm module a page
    /// drives, the task waits for the page's next frame; elsewhere it yields
    /// as `task_yield`. `HostOp::Task`.
    302 "task_next_frame" (0) SUSPEND, NO_CAP => TASK_NEXT_FRAME_ID;
    /// `mem::raw::cyclic()` (archive 11.1, #3728): whether the program has a
    /// type whose objects can close a reference cycle: a count that goes
    /// down then marks an object that lives on (`GEN_MARKED`). Native code
    /// makes it a constant of the program.
    303 "mem_cyclic" (0) HOST, NO_CAP, LEAF => MEM_CYCLIC_ID, MEM_CYCLIC_NATIVE;
    /// The panic of a resume a generator run in place cannot answer (archive
    /// 11.2, #3740): of one that is done (0), or with a word for one that has
    /// not started (1). `HostOp::Task`. Compiler-emitted only.
    304 "coro_refuse" (1) SUSPEND, NO_CAP => CORO_REFUSE_ID;
}

/// The number twin of a native that copies its last argument for another
/// thread (archive 8.48, #3245): the one to call when that value is an
/// `int`, `float` or `bool`.
pub fn host_word_value_twin(id: u16) -> Option<u16> {
    let name = HOST_NATIVES.get(usize::from(id))?.name;
    let twin = match name {
        "thread_send" => THREAD_SEND_WORD_ID,
        "thread_try_send" => THREAD_TRY_SEND_WORD_ID,
        "thread_mutex" => THREAD_MUTEX_WORD_ID,
        "thread_rwlock" => THREAD_RWLOCK_WORD_ID,
        "lock_store" => LOCK_STORE_WORD_ID,
        "rw_store" => RW_STORE_WORD_ID,
        _ => return None,
    };
    Some(twin)
}

/// A signal handler's result: keep running.
pub const SIGNAL_ACTION_CONTINUE: i64 = -1;
/// A signal handler's result: unwind the program, then end it as the
/// signal would have (re-raised with its default disposition).
pub const SIGNAL_ACTION_DEFAULT: i64 = -2;
/// `signal_on` failed: the signal cannot be handled (`KILL`, `STOP`, a fault).
pub const SIGNAL_FAIL_FORBIDDEN: i64 = -1;
/// `signal_on` failed: this platform has no such signal or no signals.
pub const SIGNAL_FAIL_UNSUPPORTED: i64 = -2;
/// `signal_on` failed: something other than Coil handles the signal.
pub const SIGNAL_FAIL_IN_USE: i64 = -3;

/// `eq_mode`: the type's `==` is not one the runtime runs; the caller compares
/// candidates from `probe` itself.
pub const KEY_EQ_COIL: i64 = 0;
/// `eq_mode`: `==` compares the words (`int`).
pub const KEY_EQ_WORD: i64 = 1;
/// `eq_mode`: `==` compares string contents (`string`).
pub const KEY_EQ_STRING: i64 = 2;
/// `eq_mode`: `==` compares enum tags (an enum whose variants carry
/// nothing, with the derived `Eq`): each value is its variant's one
/// object in a heap, so the same word is equal and two words of separate
/// heaps compare their tags.
/// Archive 8.56.
pub const KEY_EQ_TAG: i64 = 3;

/// `map_word_mode`: the type's value is not one word in a `Vec` (a lane or
/// wide element), or is not known (a type parameter): `map_put` is not for it.
pub const WORD_MODE_OTHER: i64 = 0;
/// `map_word_mode`: one number word (`int`, `float`, `bool`): no counts.
pub const WORD_MODE_NUMBER: i64 = 1;
/// `map_word_mode`: one word that may name an object (a `string`, a class
/// instance, a `Vec`, a boxed enum): stores count it.
pub const WORD_MODE_OBJECT: i64 = 2;

/// Set on the `type_id` argument of `gc_register_finalizer` when the
/// type's `drop` keeps nothing of `self` (the compiler's escape facts):
/// the runtime may run it where an object of the type is freed early, then free
/// the object. An archive without it leaves every `drop` to the collector.
/// The argument is a 16-bit `CONST` immediate: a type id at or above the
/// flag is never flagged.
pub const EARLY_DROP_FLAG: u32 = 1 << 15;

/// Set on the `type_id` argument of `gc_register_finalizer` when the
/// class's objects can close a reference cycle (reference-count plan step
/// 9): the cycle collector starts from them. The drop entry is `0` for a
/// class with no `drop` (archive minor 6).
pub const CYCLIC_TYPE_FLAG: u32 = 1 << 16;
/// The same for a class that cannot close one but whose fields can reach a
/// class that can: a cycle collection looks into its objects.
pub const HOLDS_CYCLIC_TYPE_FLAG: u32 = 1 << 18;

/// Set on the `type_id` argument of `gc_register_finalizer` for a `shared
/// class`: an identity, whose objects copy-on-write never copies (a generic
/// body makes a value of its type parameter unique before a write without
/// knowing the type). The drop entry is `0` for a class with no `drop`
/// (archive minor 47).
pub const IDENTITY_TYPE_FLAG: u32 = 1 << 17;

/// Low 16 bits of a `HostInvoke` operand are the argument count.
pub const HOST_INVOKE_ARITY_MASK: u32 = 0xFFFF;
/// Bits `[17:16]` select the Option/Result host-edge layout (archive minor 2).
pub const HOST_ENUM_LAYOUT_SHIFT: u32 = 16;
pub const HOST_ENUM_LAYOUT_MASK: u32 = 0x3;
/// Boxed `ObjEnum` (default; old archives leave these bits clear).
pub const HOST_ENUM_LAYOUT_BOXED: u32 = 0;
/// Pointer-niche `Option` (`None` = `0`, `Some` = object address).
pub const HOST_ENUM_LAYOUT_OPTION_NICHE: u32 = 1;
/// Heap-heap `Result` (`Ok` = aligned pointer, `Err` = `pointer | 1`).
pub const HOST_ENUM_LAYOUT_RESULT_NICHE: u32 = 2;
/// Two words: the native returns the variant's payload word (`0` when it
/// has none) and leaves its tag in the native context's second return
/// word, with no enum object made (`Option<int>`, `Result<int, E>`).
pub const HOST_ENUM_LAYOUT_PAIR: u32 = 3;

/// A MIR `HostInvoke` layout byte's bits above the layout (its low 2 bits,
/// [`HOST_ENUM_LAYOUT_MASK`]), with [`HOST_ENUM_LAYOUT_BOXED`] only: the
/// word kind (`WORD_*`) of a boxed result's `Some` / `Ok` payload at bits
/// `[3:2]` and of its `Err` payload at bits `[5:4]` (MIR section format 21).
pub const HOST_PAYLOAD_KINDS_SHIFT: u32 = 2;

/// A boxed host result's layout byte with its payloads' word kinds.
pub const fn host_layout_with_kinds(some_ok: u8, err: u8) -> u8 {
    ((some_ok & 3) << HOST_PAYLOAD_KINDS_SHIFT) | ((err & 3) << (HOST_PAYLOAD_KINDS_SHIFT + 2))
}

/// The layout of a `HostInvoke` layout byte, without its payload kinds.
pub const fn host_layout_base(layout: u32) -> u32 {
    layout & HOST_ENUM_LAYOUT_MASK
}

/// The word kind a boxed host result's payload of `variant` takes from its
/// layout bits: `0` is `Some` / `Ok`, `1` is `Err`.
pub const fn host_payload_kind(layout: u32, variant: u32) -> u8 {
    ((layout >> (HOST_PAYLOAD_KINDS_SHIFT + 2 * variant)) & 3) as u8
}

/// A `vec_stamp` kinds argument with this bit set stamps an enum by its tag:
/// byte `t` of the argument (`t` < 4) is the packed payload kinds a variant of
/// tag `t` takes, so one stamp covers a shared body's boxed `Option` /
/// `Result` whichever variant a native made.
pub const VEC_STAMP_BY_TAG: i64 = 1 << 62;

/// Pack `HostInvoke` arity and host-edge Option/Result layout into one operand.
pub const fn pack_host_invoke_operand(arity: u32, layout: u32) -> u32 {
    (arity & HOST_INVOKE_ARITY_MASK) | ((layout & HOST_ENUM_LAYOUT_MASK) << HOST_ENUM_LAYOUT_SHIFT)
}

/// Argument count from a `HostInvoke` operand.
pub const fn host_invoke_arity(operand: u32) -> u32 {
    operand & HOST_INVOKE_ARITY_MASK
}

/// Host-edge Option/Result layout from a `HostInvoke` operand.
pub const fn host_invoke_enum_layout(operand: u32) -> u32 {
    (operand >> HOST_ENUM_LAYOUT_SHIFT) & HOST_ENUM_LAYOUT_MASK
}

pub const PACKED_DOT: &str = "packed_dot";
pub const PACKED_MATMUL: &str = "packed_matmul";
pub const PACKED_MATRIX_ZIP: &str = "packed_matrix_zip";
pub const PACKED_MATRIX_NEG: &str = "packed_matrix_neg";
pub const PACKED_VEC_ARITH: &str = "packed_vec_arith";

// Every row's id is its index (so its consts name their row), and the
// table only grows.
const _: () = {
    assert!(HOST_NATIVES.len() == 305);
    let mut i = 0;
    while i < HOST_NATIVES.len() {
        assert!(HOST_NATIVES[i].id as usize == i, "a host native's id is not its index");
        i += 1;
    }
};

/// HostInvoke id for a standard native name.
pub fn host_native_id(name: &str) -> Option<usize> {
    HOST_NATIVES
        .iter()
        .find(|e| e.name == name)
        .map(|e| e.id as usize)
}

/// Natives the compiler may call with a direct host call:
/// plain functions of their arguments that always return a value and never
/// park, open descriptors or switch tasks. The runtime registers each of them
/// with a direct function (`NativeFn::direct`; a machine test checks it).
pub const DIRECT_HOST_NATIVES: &[&str] = &[
    "ord",
    "char",
    "hash_string",
    "black_box",
    "string_byte_at",
    "string_slice_bytes",
    "string_find_from",
    "string_rfind",
    "string_match_at",
    STRING_KEEP_NATIVE,
    STRING_CONCAT_NATIVE,
    HASH_COMBINE_NATIVE,
    "vec_with_capacity",
    "vec_capacity",
    "vec_reserve",
    "vec_stamp",
    "vec_clear",
    "vec_pop",
    "vec_remove",
    "vec_from_array",
    "vec_extend_range",
    "vec_fill",
    VEC_DRAIN_NATIVE,
    VEC_ROTATE_IN_NATIVE,
    "symbol_next_id",
    "key_index_table",
    "key_index_probe",
    "key_index_insert",
    "key_index_remove",
    "key_index_compact",
    "key_index_retain",
    "key_index_clear",
    "key_index_find",
    "key_index_eq_mode",
    "map_table",
    "map_find",
    "map_upsert",
    "map_probe",
    "map_add",
    "map_live",
    "map_len",
    "map_remove",
    "map_compact",
    "map_clear",
    "map_put",
    "map_word_mode",
];

/// Whether standard native `id` is in [`DIRECT_HOST_NATIVES`].
/// Whether host native `id` writes only number words, into arrays of
/// numbers (the key index's table, hashes and live flags): it drops and
/// stores no reference, so the counts need no look at its arguments and a
/// borrowed load stays valid across it.
/// Host natives whose result is always a number (a hash, a slot index, a
/// byte, an order, the index a bulk copy stops at): it never names an
/// object, so a frame does not count it.
pub fn host_returns_number(id: u64) -> bool {
    [
        HASH_STRING_ID,
        HASH_COMBINE_ID,
        KEY_INDEX_EQ_MODE_ID,
        KEY_INDEX_FIND_ID,
        MAP_FIND_ID,
        MAP_UPSERT_ID,
        MAP_PROBE_ID,
        MAP_ADD_ID,
        MAP_LEN_ID,
        MAP_PUT_ID,
        MAP_WORD_MODE_ID,
        STRING_BYTE_AT_ID,
        STRING_COMPARE_ID,
        VEC_EXTEND_RANGE_ID,
        VEC_FILL_ID,
        NUM_MUL_FITS_ID,
    ]
        .iter()
        .any(|&k| u64::from(k) == id)
}

pub fn host_writes_only_numbers(id: u64) -> bool {
    [
        KEY_INDEX_INSERT_ID,
        KEY_INDEX_REMOVE_ID,
        KEY_INDEX_COMPACT_ID,
        KEY_INDEX_CLEAR_ID,
        MAP_UPSERT_ID,
        MAP_ADD_ID,
        MAP_REMOVE_ID,
        MAP_COMPACT_ID,
        MAP_CLEAR_ID,
    ]
    .iter()
    .any(|&k| u64::from(k) == id)
}

/// Whether host native `id` is a [`HostReach::Leaf`]: a call to it needs no
/// rooting of what its caller borrows or owns (no home for an unwind, no
/// count of its own on a borrowed load, no snapshot of its arguments'
/// words in the runtime). An id past the table is not.
pub fn host_is_leaf(id: u64) -> bool {
    usize::try_from(id).ok().and_then(|i| HOST_NATIVES.get(i)).is_some_and(|n| n.reach == HostReach::Leaf)
}

/// Host natives that may run Coil code, switch tasks, wait or collect
/// ([`host_enters_runtime`]).
const ENTERS_RUNTIME: &[&str] = &[
    "open", "close", "read", "write", "await_readable", "await_writable", "drive", "tcp_connect",
    "tcp_connect_timeout", "tcp_listen", "tcp_accept", "tcp_peer_addr", "tcp_local_addr",
    "tcp_set_nodelay", "tcp_shutdown", "udp_bind", "udp_connect", "udp_send_to", "udp_recv_from",
    "udp_local_port", "time_timestamp", "time_sleep_ms", "time_instant_now", "time_elapsed_nanos",
    "time_elapsed_millis", "time_period", "time_add", "time_sub", "time_period_add",
    "time_period_sub", "time_date", "time_date_from_period", "time_date_from_epoch_period",
    "time_epoch", "time_format", "time_parse", "env_exit", "thread_spawn", "thread_join",
    "thread_detach", "thread_channel", "thread_send", "thread_recv", "thread_try_send",
    "thread_try_recv", "thread_close", "thread_mutex", "thread_with_lock", "thread_lock",
    "thread_try_lock", "thread_unlock", "thread_rwlock", "thread_with_read", "thread_with_write",
    "thread_try_read", "thread_try_write", "packed_dot", "packed_matmul", "packed_matrix_zip",
    "packed_matrix_neg", "packed_vec_arith", "wait_ready", "gc_collect", "gc_register_finalizer",
    "vec_insert", "stream_attach", "stream_park", "clock_sleep_ms", "result_unit_probe",
    "simd_axpy_reduce", "thread_spawn_shared", "stream_fd", "task_scope_open", "task_scope_close",
    "task_scope_error", "task_spawn", "task_join", "task_error", "task_sleep", "task_yield",
    "task_cancel", "task_shield_enter", "task_shield_exit", "task_cond_new", "task_cond_wait",
    "task_cond_notify", "contract_fail", "ffi_read_ints", "values_eq_shaped", "gc_region_enter",
    "gc_region_exit", "coro_close", "entropy_bytes", "lock_acquire", "rw_acquire_read",
    "rw_acquire_write", "startup_restore", "thread_freeze", "thread_send_word",
    "thread_try_send_word", "thread_mutex_word", "thread_rwlock_word", "lock_store_word",
    "rw_store_word", "io_wait_fd", "io_wait_handle", "task_next_frame", "coro_refuse",
];

/// Whether a call of host native `id` may run Coil code (a `drop`, a task,
/// a lock's body), switch tasks, wait or collect: its caller names its
/// frame and its owned words for the while.
pub fn host_enters_runtime(id: u64) -> bool {
    static SET: std::sync::LazyLock<Vec<bool>> = std::sync::LazyLock::new(|| HOST_NATIVES.iter().map(|n| ENTERS_RUNTIME.contains(&n.name)).collect());
    usize::try_from(id).ok().and_then(|i| SET.get(i)).copied().unwrap_or(false)
}

/// The name of host native `id` when it may block a `#[realtime]` call: it
/// may park, wait on another thread, do IO, collect or run another program.
/// `thread::Atomic` / `SharedBuffer` cells are fine (one atomic load or
/// store); other thread natives (spawn, join, channels, locks) wait.
pub fn host_may_block(id: usize) -> Option<&'static str> {
    use EffectFlags as E;
    let native = HOST_NATIVES.get(id)?;
    let cells = usize::from(THREAD_ATOMIC_NEW_ID)..=usize::from(THREAD_BUFFER_COPY_FROM_ID);
    let thread = native.effects.contains(E::THREAD) && !cells.contains(&id);
    let sleep = id == usize::from(CLOCK_SLEEP_MS_ID);
    let waits = [E::SUSPEND, E::ATTACH_PARK, E::READ, E::WRITE, E::NET, E::EXEC, E::GC].iter().any(|&b| native.effects.contains(b));
    ((thread || sleep || waits) && id != usize::from(REALTIME_EXIT_ID)).then_some(native.name)
}

pub fn host_native_is_direct(id: usize) -> bool {
    HOST_NATIVES
        .get(id)
        .is_some_and(|n| n.id as usize == id && DIRECT_HOST_NATIVES.contains(&n.name))
}

/// `(name, id)` pairs for compiler `register_native_id`.
pub fn host_native_ids() -> impl Iterator<Item = (&'static str, usize)> {
    HOST_NATIVES.iter().map(|e| (e.name, e.id as usize))
}

/// True when `name` is a libc/CRT process-exec symbol, or one that reaches
/// one without naming it: a raw `syscall`, forking or cloning the process,
/// tracing it, or looking a function up by name at run time
/// (`dlsym(…, "execve")`, `GetProcAddress`). With the system libraries of
/// [`SystemLibrary`] also `LoadModule`, Launch Services' `LSOpen…` and the
/// `CFBundle` loaders, which start or load a program the same way.
pub fn is_ffi_exec_symbol(name: &str) -> bool {
    let n = name.trim().trim_matches('_').to_ascii_lowercase();
    matches!(
        n.as_str(),
        "system"
            | "wsystem"
            | "libc_system"
            | "exec"
            | "execl"
            | "execle"
            | "execlp"
            | "execv"
            | "execvp"
            | "execvpe"
            | "execve"
            | "fexecve"
            | "execveat"
            | "posix_spawn"
            | "posix_spawnp"
            | "popen"
            | "createprocessa"
            | "createprocessw"
            | "createprocessasusera"
            | "createprocessasuserw"
            | "shellexecutea"
            | "shellexecutew"
            | "shellexecuteexa"
            | "shellexecuteexw"
            | "winexec"
            | "syscall"
            | "fork"
            | "vfork"
            | "clone"
            | "clone3"
            | "ptrace"
            | "dlopen"
            | "dlmopen"
            | "dlsym"
            | "dlvsym"
            | "loadlibrarya"
            | "loadlibraryw"
            | "loadlibraryexa"
            | "loadlibraryexw"
            | "getprocaddress"
            | "loadpackagedlibrary"
            | "loadmodule"
            | "createprocessinternalw"
            | "lsopencfurlref"
            | "lsopenfromurlspec"
            | "lsopenurlswithrole"
            | "lsopenfsref"
            | "lsopenfromrefspec"
            | "lsopenapplication"
            | "lsopenitemswithrole"
            | "cfbundleloadexecutable"
            | "cfbundleloadexecutableandreturnerror"
            | "cfbundlegetfunctionpointerforname"
            | "cfbundlegetfunctionpointersfornames"
            | "cfbundlegetdatapointerforname"
            | "cfbundlegetdatapointersfornames"
    )
}

/// Filename stem for the `dload` gate (`/abs/libfoo.so` → `foo`).
pub fn dload_request_stem(name: &str) -> String {
    let file = std::path::Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    library_stem(file)
}

/// Whether `name` (or its stem) refers to the C standard library.
pub fn is_libc_alias(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "c" | "libc" | "libc.so.6" | "libsystem" | "libsystem.b.dylib" | "ucrtbase" | "msvcrt"
    ) || {
        let stem = library_stem(&lower);
        matches!(
            stem.as_str(),
            "c" | "system" | "system.b" | "ucrtbase" | "msvcrt"
        )
    }
}

/// A library an `extern` block may name under `--allow-libc` alone, with
/// no pin: one the operating system ships, loaded from where the system
/// keeps it and never found by search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemLibrary {
    /// The C library (`extern "c"`, [`is_libc_alias`]).
    C,
    /// A macOS system framework (`extern "CoreServices"`), in
    /// `/System/Library/Frameworks`; the name as the framework spells it.
    Framework(&'static str),
    /// A Windows system DLL (`extern "kernel32"`), from `System32`; the
    /// file stem.
    WindowsDll(&'static str),
}

/// The macOS frameworks an `extern` block may name ([`SystemLibrary::Framework`]).
pub const SYSTEM_FRAMEWORKS: &[&str] = &["CoreFoundation", "CoreServices"];

/// The Windows DLLs an `extern` block may name ([`SystemLibrary::WindowsDll`]).
pub const SYSTEM_DLLS: &[&str] = &["kernel32"];

/// The system library `name` refers to, if any: a libc alias, a framework
/// in [`SYSTEM_FRAMEWORKS`] (`CoreServices`, `CoreServices.framework`) or a
/// DLL in [`SYSTEM_DLLS`] (`kernel32`, `kernel32.dll`), case ignored.
pub fn system_library(name: &str) -> Option<SystemLibrary> {
    if is_libc_alias(name) {
        return Some(SystemLibrary::C);
    }
    let lower = name.to_ascii_lowercase();
    let framework = lower.strip_suffix(".framework").unwrap_or(&lower);
    if let Some(f) = SYSTEM_FRAMEWORKS.iter().find(|f| f.eq_ignore_ascii_case(framework)) {
        return Some(SystemLibrary::Framework(f));
    }
    let dll = lower.strip_suffix(".dll").unwrap_or(&lower);
    SYSTEM_DLLS.iter().find(|d| d.eq_ignore_ascii_case(dll)).map(|d| SystemLibrary::WindowsDll(d))
}

/// Whether `name` (or its stem) is a [`SystemLibrary`].
pub fn is_system_library(name: &str) -> bool {
    system_library(name).is_some() || system_library(&dload_request_stem(name)).is_some()
}

/// Strip a known shared-library suffix and optional `lib` prefix.
pub fn library_stem(name: &str) -> String {
    let mut stem = name.to_string();
    if let Some(idx) = stem.find(".so.") {
        stem.truncate(idx);
    } else if let Some(stripped) = stem.strip_suffix(".so") {
        stem = stripped.to_string();
    } else if let Some(stripped) = stem.strip_suffix(".dylib") {
        stem = stripped.to_string();
    } else if let Some(stripped) = stem.strip_suffix(".dll") {
        stem = stripped.to_string();
    }
    if let Some(stripped) = stem.strip_prefix("lib")
        && !stripped.is_empty() {
            stem = stripped.to_string();
        }
    stem
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_libraries_by_name() {
        assert_eq!(system_library("c"), Some(SystemLibrary::C));
        assert_eq!(system_library("libc.so.6"), Some(SystemLibrary::C));
        assert_eq!(system_library("Kernel32.DLL"), Some(SystemLibrary::WindowsDll("kernel32")));
        assert_eq!(system_library("coreservices"), Some(SystemLibrary::Framework("CoreServices")));
        assert_eq!(system_library("CoreFoundation.framework"), Some(SystemLibrary::Framework("CoreFoundation")));
        assert_eq!(system_library("user32"), None);
        assert_eq!(system_library("sum"), None);
        assert!(is_system_library("/System/Library/Frameworks/CoreServices.framework/CoreServices"));
        assert!(is_ffi_exec_symbol("WinExec") && is_ffi_exec_symbol("LoadModule") && is_ffi_exec_symbol("LSOpenCFURLRef"));
        assert!(is_ffi_exec_symbol("CFBundleGetFunctionPointerForName"));
    }

    #[test]
    fn a_boxed_layout_carries_its_payload_kinds() {
        let bits = HOST_ENUM_LAYOUT_BOXED | u32::from(host_layout_with_kinds(crate::WORD_POINTER, crate::WORD_SCALAR));
        assert_eq!(host_layout_base(bits), HOST_ENUM_LAYOUT_BOXED);
        assert_eq!(host_payload_kind(bits, 0), crate::WORD_POINTER);
        assert_eq!(host_payload_kind(bits, 1), crate::WORD_SCALAR);
        assert_eq!(host_payload_kind(HOST_ENUM_LAYOUT_PAIR, 0), crate::WORD_UNKNOWN);
    }

    #[test]
    fn frozen_tail_ids() {
        assert_eq!(host_native_id(STREAM_ATTACH_NATIVE), Some(119));
        assert_eq!(host_native_id(STREAM_PARK_NATIVE), Some(120));
        assert_eq!(host_native_id(CLOCK_WALL_NANOS_NATIVE), Some(121));
        assert_eq!(host_native_id(CLOCK_MONO_NANOS_NATIVE), Some(122));
        assert_eq!(host_native_id(CLOCK_SLEEP_MS_NATIVE), Some(123));
        assert_eq!(host_native_id(RESULT_UNIT_PROBE_NATIVE), Some(124));
        assert_eq!(host_native_id("math_atan"), Some(125));
        assert_eq!(host_native_id("math_tanh"), Some(135));
        assert_eq!(host_native_id(SIMD_AXPY_REDUCE_NATIVE), Some(136));
        assert_eq!(host_native_id(THREAD_SPAWN_SHARED_NATIVE), Some(137));
        assert_eq!(host_native_id("task_scope_open"), Some(TASK_SCOPE_OPEN_ID as usize));
        assert_eq!(host_native_id("task_yield"), Some(TASK_YIELD_ID as usize));
        assert_eq!(host_native_id(UNWIND_RESUME_NATIVE), Some(UNWIND_RESUME_ID as usize));
        assert_eq!(HOST_NATIVES[24].name, "udp_local_port");
        for (i, e) in HOST_NATIVES.iter().enumerate() {
            assert_eq!(e.id as usize, i, "{} id drifted", e.name);
        }
    }

    /// A name lookup finds its own row: no two natives share a name.
    #[test]
    fn host_native_names_are_unique() {
        for e in HOST_NATIVES {
            assert_eq!(host_native_id(e.name), Some(e.id as usize), "{} is not unique", e.name);
        }
    }

    /// A leaf row is one the table names: the default is the runtime, and
    /// no task, io or collector native is a leaf.
    #[test]
    fn leaf_natives_are_marked_ones() {
        assert!(host_is_leaf(u64::from(STRING_SLICE_BYTES_ID)));
        assert!(host_is_leaf(u64::from(VEC_EXTEND_RANGE_ID)));
        assert!(!host_is_leaf(u64::from(HASH_STRING_ID)));
        assert!(!host_is_leaf(u64::from(GC_ROOT_ID)));
        assert!(!host_is_leaf(u64::from(VEC_STAMP_ID)));
        assert!(!host_is_leaf(HOST_NATIVES.len() as u64));
        // `thread::Atomic` and `SharedBuffer` cells are leaves with the
        // `THREAD` effect: another thread writes them, so no call is pure,
        // but each is one atomic load or store that spawns, joins and
        // parks nothing.
        let cells = THREAD_ATOMIC_NEW_ID..=THREAD_BUFFER_COPY_FROM_ID;
        for n in HOST_NATIVES.iter().filter(|n| n.reach == HostReach::Leaf) {
            use crate::EffectFlags as E;
            let e = n.effects;
            assert!(![E::GC, E::SUSPEND, E::ATTACH_PARK, E::YIELD, E::FFI, E::UNKNOWN, E::EXEC].iter().any(|&b| e.contains(b)), "{} is a leaf", n.name);
            assert!(!e.contains(E::THREAD) || cells.contains(&n.id), "{} is a leaf", n.name);
        }
        for name in ["thread_spawn", "thread_join"] {
            assert!(!host_is_leaf(host_native_id(name).expect("a thread native") as u64), "{name} is a leaf");
        }
    }

    #[test]
    fn dload_request_stem_strips_lib_and_suffix() {
        assert_eq!(dload_request_stem("libsum.so"), "sum");
        assert_eq!(dload_request_stem("/abs/libtime.so"), "time");
        assert_eq!(dload_request_stem("c"), "c");
    }

    #[test]
    fn ffi_exec_symbol_aliases() {
        assert!(is_ffi_exec_symbol("system"));
        assert!(is_ffi_exec_symbol("execve"));
        assert!(is_ffi_exec_symbol("_wsystem"));
        assert!(is_ffi_exec_symbol("syscall"));
        assert!(is_ffi_exec_symbol("dlsym"));
        assert!(is_ffi_exec_symbol("GetProcAddress"));
        assert!(!is_ffi_exec_symbol("inotify_init1"));
        assert!(!is_ffi_exec_symbol("strlen"));
    }

    #[test]
    fn natives_that_enter_the_runtime_exist() {
        for name in ENTERS_RUNTIME {
            assert!(HOST_NATIVES.iter().any(|n| n.name == *name), "{name}");
        }
        assert!(host_enters_runtime(host_native_id("task_spawn").unwrap() as u64));
        assert!(!host_enters_runtime(u64::from(HASH_COMBINE_ID)));
        assert_eq!(host_may_block(usize::from(CLOCK_SLEEP_MS_ID)), Some("clock_sleep_ms"));
    }

    #[test]
    fn host_invoke_operand_packs_layout_in_high_bits() {
        let packed = pack_host_invoke_operand(3, HOST_ENUM_LAYOUT_OPTION_NICHE);
        assert_eq!(host_invoke_arity(packed), 3);
        assert_eq!(
            host_invoke_enum_layout(packed),
            HOST_ENUM_LAYOUT_OPTION_NICHE
        );
        assert_eq!(host_invoke_enum_layout(3), HOST_ENUM_LAYOUT_BOXED);
    }
}

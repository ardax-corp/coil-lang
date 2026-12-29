//! Compiler-provided virtual modules (`prelude`, `ffi`, …).
//!
//! These are not `.coil` files on disk. `use` resolves against this
//! registry before falling back to search-root path
//! discovery, and every file gets an implicit prelude import.

use rustc_hash::FxHashMap as HashMap;

/// Canonical module path for Option / Result.
pub const PRELUDE_MODULE: &str = "prelude";

/// Canonical module path for operator / comparison traits.
pub const PRELUDE_OPS_MODULE: &str = "prelude::ops";

/// Canonical module path for FFI callables (`dload` / `declare` / `invoke`).
pub const FFI_MODULE: &str = "ffi";

/// Canonical module path for FFI type-tag constructors (`Int`, `Ptr`, …).
pub const FFI_TYPES_MODULE: &str = "ffi::types";

/// Canonical module path for linear-algebra helpers (`dot` / `matmul` / `cross`).
pub const PRELUDE_MATH_MODULE: &str = "prelude::math";

/// Canonical module path for IO streams (`open`, `read`, `Stream`, …).
pub const IO_MODULE: &str = "io";

/// Canonical module path for string helpers (`format`, `from_bytes`, `to_bytes`).
pub const STRING_MODULE: &str = "string";

/// TCP helpers under `io::net::tcp` (`connect`, `listen`, …).
pub const IO_NET_TCP_MODULE: &str = "io::net::tcp";

/// UDP helpers under `io::net::udp` (`bind`, `send_to`, …).
pub const IO_NET_UDP_MODULE: &str = "io::net::udp";

/// Canonical module path for OS threads, channels, and locks.
pub const THREAD_MODULE: &str = "thread";

/// Path-oriented filesystem helpers (`exists`, `realpath`, …).
pub const IO_FS_MODULE: &str = "io::fs";

/// Terminal helpers on a stream (`is_tty`, `size`, `enter_raw`, …).
pub const IO_TTY_MODULE: &str = "io::tty";

/// Process environment (`args`, `var`, `exec`, …).
pub const ENV_MODULE: &str = "env";

// PCRE2 regex moved to coil-regex. Cryptographic primitives moved to coil-crypto.

/// Explicit GC pins and weak handles (`root`, `weak`, `Root`, `Weak`, …).
pub const GC_MODULE: &str = "gc";

/// Process clocks (`wall_nanos`, `mono_nanos`, `sleep_ms`). Not virtual `time`.
pub const CLOCK_MODULE: &str = "clock";

/// Per-function keys and a process-wide id counter (`fn_key`, `next_id`).
pub const SYMBOL_MODULE: &str = "symbol";

/// Bytes from the OS CSPRNG (`bytes`).
pub const ENTROPY_MODULE: &str = "entropy";

/// The key index natives collections keyed by any `Hash + Eq` type build
/// on (`table`, `probe`, `insert`, …). The stdlib `collections::KeyIndex`
/// wraps them.
pub const KEY_INDEX_MODULE: &str = "key_index";

/// Task scheduler natives behind the embedded `task` module (`task::scope`, …).
/// Not meant for direct use: the `task` module wraps them.
pub const PRELUDE_TASK_MODULE: &str = "prelude::task";

/// Child-process natives behind the embedded `process` module.
pub const PRELUDE_PROCESS_MODULE: &str = "prelude::process";

/// Signal-handler natives behind the embedded `signal` module.
pub const PRELUDE_SIGNAL_MODULE: &str = "prelude::signal";

/// Lock primitives the embedded `thread_locks` module (`thread::with_lock`
/// and kin, in Coil) builds on: raw holds and value loads / stores.
pub const PRELUDE_THREAD_MODULE: &str = "prelude::thread";

/// The float-bit natives the embedded `ffi_buffers` module
/// (`ffi::types::Float32Buf`, in Coil) stores C `float`s with.
pub const PRELUDE_FFI_MODULE: &str = "prelude::ffi";

/// The seeded hash combiner the core prelude's `hash_combine` (and so
/// every tuple, record and derived `Hash`) mixes part hashes with.
pub const PRELUDE_HASH_MODULE: &str = "prelude::hash";

/// The number operations coil-stdlib's `math::sqrt` and `arith`'s
/// wrapping, checked, saturating and overflowing forms build on (#3275):
/// host natives that native code and wasm lower to one instruction.
pub const PRELUDE_NUM_MODULE: &str = "prelude::num";

/// Loads, stores and atomics through an address held as an `int`
/// (`docs/internals/memory-strategy.md`, step 1): what a memory strategy
/// written in Coil works with. A module that names it needs
/// `--allow-memory`.
pub const MEM_RAW_MODULE: &str = "mem::raw";

/// The counting strategy's slow paths (step 3): what its inline hooks
/// call for an object they cannot count in place. Gated as `mem::raw`.
pub const MEM_COUNTING_MODULE: &str = "mem::counting";
/// `mem::region`: the region natives a `#[memory(Arena)] region { }` is
/// compiled to (`docs/internals/memory-strategy.md`, step 4c).
pub const MEM_REGION_MODULE: &str = "mem::region";
/// `mem::os`: OS pages, which every memory strategy gets its memory from
/// (`docs/internals/memory-in-coil.md`, step 7). Gated as `mem::raw`.
pub const MEM_OS_MODULE: &str = "mem::os";

/// Prelude callables exported from virtual modules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PreludeFn {
    Dot,
    MatMul,
    Cross,
    /// Construct a nominal `Matrix` from nested static rows.
    Matrix,
    /// Cell-wise presence intersection of two matrices → `byte` mask.
    Intersect,
    /// Cells present in the left matrix and absent from the right → `byte` mask.
    Diff,
    /// The identity, through the `black_box` host native the optimizer
    /// cannot see through.
    BlackBox,
    /// `symbol::fn_key()`: the enclosing function's compile-time key, an
    /// `int` literal once the HIR is built (never a call at run time).
    FnKey,
}

impl PreludeFn {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dot => "dot",
            Self::MatMul => "matmul",
            Self::Cross => "cross",
            Self::Matrix => "matrix",
            Self::Intersect => "intersect",
            Self::Diff => "diff",
            Self::BlackBox => "black_box",
            Self::FnKey => "fn_key",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "dot" => Some(Self::Dot),
            "matmul" => Some(Self::MatMul),
            "cross" => Some(Self::Cross),
            "matrix" => Some(Self::Matrix),
            "intersect" => Some(Self::Intersect),
            "diff" => Some(Self::Diff),
            "black_box" => Some(Self::BlackBox),
            "fn_key" => Some(Self::FnKey),
            _ => None,
        }
    }
}

/// The scalar float functions `prelude::math` exported as host natives
/// until they moved to coil-stdlib's userland `math` module.
pub const REMOVED_MATH_FNS: &[&str] = &[
    "sin", "cos", "tan", "sqrt", "floor", "ceil", "exp", "ln", "atan", "atan2", "asin", "acos",
    "log10", "log2", "cbrt", "sinh", "cosh", "tanh",
];
/// [`REMOVED_MATH_FNS`] are coil-stdlib's `math` module now.
const REMOVED_MATH_HELP: &str =
    "the float functions moved from `prelude::math` to coil-stdlib's `math` module: write `use math::{sin, sqrt};` (any of `sin` … `tanh`)";

/// `ord` / `char` left the prelude for coil-stdlib's `text` module (host
/// natives 65 / 66 stay for older archives).
pub const REMOVED_PRELUDE_TEXT_FNS: &[&str] = &["ord", "char"];

/// `prelude::math::pow` was removed in favour of the `**` operator.
/// The help for `use ffi::{dload, declare, invoke, read_ints}`.
pub(crate) const REMOVED_FFI_HELP: &str = "declare the library's functions in an `extern \"lib\" { ... }` block, or load one while the program runs with the coil-ffi package (`use coil_ffi::{Library}`)";

const REMOVED_ATTACH_HELP: &str = "`io::attach` / `io::park` were removed: a stream type implements the `io::Read`, `io::Write` and `io::Close` traits instead";
const REMOVED_POW_HELP: &str =
    "`prelude::math::pow` was removed: write `base ** exponent` (checked, wrapping and saturating forms are in `arith`)";
/// `prelude::math::rem` was removed in favour of the `%` operator.
const REMOVED_REM_HELP: &str = "`prelude::math::rem` was removed: write `x % y` (the same `fmod` remainder)";

/// IO host natives exported from virtual `io` / `io::net::*` modules.
///
/// Surface names (after `use`) are short (`bind`, `connect`). Host registry
/// keys stay uniquely prefixed (`udp_bind`, `tcp_connect`) so TCP and UDP
/// never collide in [`Compiler::native`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IoBuiltin {
    Stdin,
    Stdout,
    Stderr,
    Open,
    Close,
    Read,
    Write,
    /// Write `buf[offset..]` without allocating a suffix array (`write_from`).
    WriteFrom,
    /// Old name of [`IoBuiltin::WaitReadable`]; same HostInvoke id.
    AwaitReadable,
    /// Old name of [`IoBuiltin::WaitWritable`]; same HostInvoke id.
    AwaitWritable,
    /// Park until the stream is readable (`wait_readable`).
    WaitReadable,
    /// Park until the stream is writable (`wait_writable`).
    WaitWritable,
    Drive,
    /// Block until any registered async waiter is ready (`() -> int`).
    WaitReady,
    /// Host row of `string::from_bytes` (decode `[byte]` as UTF-8); not an `io` export.
    FromBytes,
    /// Host row of `string::to_bytes` (encode `string` as UTF-8); not an `io` export.
    ToBytes,
    TcpConnect,
    TcpConnectTimeout,
    TcpListen,
    TcpAccept,
    TcpPeerAddr,
    TcpLocalAddr,
    TcpSetNodelay,
    TcpShutdown,
    /// Bind a UDP datagram socket (`host`, `port`; `port` may be `0`).
    UdpBind,
    /// Create a connected UDP socket toward (`host`, `port`).
    UdpConnect,
    /// Send a datagram to an explicit peer.
    UdpSendTo,
    /// Non-blocking recv; returns `(nbytes, peer_host, peer_port)`.
    UdpRecvFrom,
    /// Local bound port of a UDP socket (useful after `bind(..., 0)`).
    UdpLocalPort,
    /// Host-edge `Result<(), IoError>` probe (`Ok` = 0 / `Err` = pointer).
    ResultUnitProbe,
}

impl IoBuiltin {
    /// Name bound by `use` / shown in diagnostics (`bind`, `connect`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdin => "stdin",
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
            Self::Open => "open",
            Self::Close => "close",
            Self::Read => "read",
            Self::Write => "write",
            Self::WriteFrom => "write_from",
            Self::AwaitReadable => "await_readable",
            Self::AwaitWritable => "await_writable",
            Self::WaitReadable => "wait_readable",
            Self::WaitWritable => "wait_writable",
            Self::Drive => "drive",
            Self::WaitReady => "wait_ready",
            Self::FromBytes => "from_bytes",
            Self::ToBytes => "to_bytes",
            Self::TcpConnect => "connect",
            Self::TcpConnectTimeout => "connect_timeout",
            Self::TcpListen => "listen",
            Self::TcpAccept => "accept",
            Self::TcpPeerAddr => "peer_addr",
            Self::TcpLocalAddr => "local_addr",
            Self::TcpSetNodelay => "set_nodelay",
            Self::TcpShutdown => "shutdown",
            Self::UdpBind => "bind",
            Self::UdpConnect => "connect",
            Self::UdpSendTo => "send_to",
            Self::UdpRecvFrom => "recv_from",
            Self::UdpLocalPort => "local_port",
            Self::ResultUnitProbe => "result_unit_probe",
        }
    }

    /// Stable host-native registry key (unique across TCP/UDP).
    pub fn native_name(self) -> &'static str {
        match self {
            Self::Stdin
            | Self::Stdout
            | Self::Stderr
            | Self::Open
            | Self::Close
            | Self::Read
            | Self::Write
            | Self::WriteFrom
            | Self::AwaitReadable
            | Self::AwaitWritable
            | Self::Drive
            | Self::WaitReady
            | Self::FromBytes
            | Self::ToBytes => self.as_str(),
            // The new names share the old registry rows (HostInvoke ids 7 and 8).
            Self::WaitReadable => "await_readable",
            Self::WaitWritable => "await_writable",
            Self::TcpConnect => "tcp_connect",
            Self::TcpConnectTimeout => "tcp_connect_timeout",
            Self::TcpListen => "tcp_listen",
            Self::TcpAccept => "tcp_accept",
            Self::TcpPeerAddr => "tcp_peer_addr",
            Self::TcpLocalAddr => "tcp_local_addr",
            Self::TcpSetNodelay => "tcp_set_nodelay",
            Self::TcpShutdown => "tcp_shutdown",
            Self::UdpBind => "udp_bind",
            Self::UdpConnect => "udp_connect",
            Self::UdpSendTo => "udp_send_to",
            Self::UdpRecvFrom => "udp_recv_from",
            Self::UdpLocalPort => "udp_local_port",
            Self::ResultUnitProbe => "result_unit_probe",
        }
    }

    /// Core stream / file helpers on the top-level `io` module.
    pub fn core() -> &'static [IoBuiltin] {
        &[
            Self::Stdin,
            Self::Stdout,
            Self::Stderr,
            Self::Open,
            Self::Close,
            Self::Read,
            Self::Write,
            Self::WriteFrom,
            Self::WaitReadable,
            Self::WaitWritable,
            Self::AwaitReadable,
            Self::AwaitWritable,
            Self::Drive,
            Self::WaitReady,
            Self::ResultUnitProbe,
        ]
    }

    /// Exports of `io::net::tcp`.
    pub fn tcp() -> &'static [IoBuiltin] {
        &[
            Self::TcpConnect,
            Self::TcpConnectTimeout,
            Self::TcpListen,
            Self::TcpAccept,
            Self::TcpPeerAddr,
            Self::TcpLocalAddr,
            Self::TcpSetNodelay,
            Self::TcpShutdown,
        ]
    }

    /// Exports of `io::net::udp`.
    pub fn udp() -> &'static [IoBuiltin] {
        &[
            Self::UdpBind,
            Self::UdpConnect,
            Self::UdpSendTo,
            Self::UdpRecvFrom,
            Self::UdpLocalPort,
        ]
    }

    /// Every IO host native (for pipeline registration).
    pub fn all() -> &'static [IoBuiltin] {
        &[
            Self::Stdin,
            Self::Stdout,
            Self::Stderr,
            Self::Open,
            Self::Close,
            Self::Read,
            Self::Write,
            Self::AwaitReadable,
            Self::AwaitWritable,
            Self::Drive,
            Self::FromBytes,
            Self::ToBytes,
            Self::TcpConnect,
            Self::TcpConnectTimeout,
            Self::TcpListen,
            Self::TcpAccept,
            Self::TcpPeerAddr,
            Self::TcpLocalAddr,
            Self::TcpSetNodelay,
            Self::TcpShutdown,
            Self::UdpBind,
            Self::UdpConnect,
            Self::UdpSendTo,
            Self::UdpRecvFrom,
            Self::UdpLocalPort,
            // Appended after UDP so historical `IoBuiltin::all` positions stay
            // stable for any tooling that indexes this list; HostInvoke ids for
            // `wait_ready` / `write_from` come from `build_standard_host_natives`
            // (append-only). Leftover TLS HostInvoke was dropped.
            Self::WaitReady,
            Self::WriteFrom,
            Self::ResultUnitProbe,
        ]
    }
}

/// String helpers exported from virtual `string`.
///
/// `format` is a compiler intrinsic that lowers to the `FORMAT` host call;
/// byte conversion helpers use the `from_bytes` / `to_bytes` host-native rows.
/// Byte reads and search are `s[i]` and plain loops (`text::` in coil-stdlib),
/// which the compiler vectorises (`docs/internals/byte-simd.md`); the
/// `string_byte_at` native stays as what `s[i]` lowers to, and the
/// `string_find_from` / `string_rfind` / `string_match_at` rows only for
/// older archives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StringBuiltin {
    Format,
    FromBytes,
    ToBytes,
    /// `slice_bytes(s, start, end) -> Result<string, IoError>`.
    SliceBytes,
}

impl StringBuiltin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Format => "format",
            Self::FromBytes => "from_bytes",
            Self::ToBytes => "to_bytes",
            Self::SliceBytes => "slice_bytes",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::all().iter().copied().find(|k| k.as_str() == name)
    }

    pub fn native_name(self) -> Option<&'static str> {
        match self {
            Self::Format => None,
            Self::FromBytes => Some(IoBuiltin::FromBytes.native_name()),
            Self::ToBytes => Some(IoBuiltin::ToBytes.native_name()),
            Self::SliceBytes => Some("string_slice_bytes"),
        }
    }

    pub fn all() -> &'static [StringBuiltin] {
        &[
            Self::Format,
            Self::FromBytes,
            Self::ToBytes,
            Self::SliceBytes,
        ]
    }
}

/// Thread host natives exported from virtual `thread`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThreadBuiltin {
    Spawn,
    Join,
    Detach,
    Channel,
    Send,
    Recv,
    TrySend,
    TryRecv,
    Close,
    Mutex,
    WithLock,
    Lock,
    TryLock,
    Unlock,
    Rwlock,
    WithRead,
    WithWrite,
    TryRead,
    TryWrite,
}

impl ThreadBuiltin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Join => "join",
            Self::Detach => "detach",
            Self::Channel => "channel",
            Self::Send => "send",
            Self::Recv => "recv",
            Self::TrySend => "try_send",
            Self::TryRecv => "try_recv",
            Self::Close => "close",
            Self::Mutex => "mutex",
            Self::WithLock => "with_lock",
            Self::Lock => "lock",
            Self::TryLock => "try_lock",
            Self::Unlock => "unlock",
            Self::Rwlock => "rwlock",
            Self::WithRead => "with_read",
            Self::WithWrite => "with_write",
            Self::TryRead => "try_read",
            Self::TryWrite => "try_write",
        }
    }

    pub fn native_name(self) -> &'static str {
        match self {
            Self::Spawn => "thread_spawn",
            Self::Join => "thread_join",
            Self::Detach => "thread_detach",
            Self::Channel => "thread_channel",
            Self::Send => "thread_send",
            Self::Recv => "thread_recv",
            Self::TrySend => "thread_try_send",
            Self::TryRecv => "thread_try_recv",
            Self::Close => "thread_close",
            Self::Mutex => "thread_mutex",
            Self::WithLock => "thread_with_lock",
            Self::Lock => "thread_lock",
            Self::TryLock => "thread_try_lock",
            Self::Unlock => "thread_unlock",
            Self::Rwlock => "thread_rwlock",
            Self::WithRead => "thread_with_read",
            Self::WithWrite => "thread_with_write",
            Self::TryRead => "thread_try_read",
            Self::TryWrite => "thread_try_write",
        }
    }

    pub fn all() -> &'static [ThreadBuiltin] {
        &[
            Self::Spawn,
            Self::Join,
            Self::Detach,
            Self::Channel,
            Self::Send,
            Self::Recv,
            Self::TrySend,
            Self::TryRecv,
            Self::Close,
            Self::Mutex,
            Self::WithLock,
            Self::Lock,
            Self::TryLock,
            Self::Unlock,
            Self::Rwlock,
            Self::WithRead,
            Self::WithWrite,
            Self::TryRead,
            Self::TryWrite,
        ]
    }
}

/// GC host natives exported from virtual `gc` (`Root` / `Weak`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GcBuiltin {
    Root,
    Unroot,
    Get,
    Weak,
    Upgrade,
    HeapBytes,
    Collect,
    SetAutoCollect,
}

impl GcBuiltin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Unroot => "unroot",
            Self::Get => "get",
            Self::Weak => "weak",
            Self::Upgrade => "upgrade",
            Self::HeapBytes => "heap_bytes",
            Self::Collect => "collect",
            Self::SetAutoCollect => "set_auto_collect",
        }
    }

    pub fn native_name(self) -> &'static str {
        match self {
            Self::Root => "gc_root",
            Self::Unroot => "gc_unroot",
            Self::Get => "gc_get",
            Self::Weak => "gc_weak",
            Self::Upgrade => "gc_upgrade",
            Self::HeapBytes => "gc_heap_bytes",
            Self::Collect => "gc_collect",
            Self::SetAutoCollect => "gc_set_auto_collect",
        }
    }

    pub fn all() -> &'static [GcBuiltin] {
        &[
            Self::Root,
            Self::Unroot,
            Self::Get,
            Self::Weak,
            Self::Upgrade,
            Self::HeapBytes,
            Self::Collect,
            Self::SetAutoCollect,
        ]
    }
}

/// One item exported by a virtual module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuiltinExport {
    /// Built-in sum type (`Option`, `Result`). Internal registry key is `name`.
    Enum { name: &'static str },
    /// Built-in typeclass (`Eq`, `Num`, …). Internal key is `name`.
    TypeClass { name: &'static str },
    /// FFI tag constructor (`Int`, `Ptr`, …) → same tags as historical `FFIType::X`.
    FfiTag { variant: &'static str },
    /// Prelude/test callable (`assert`, …).
    Fn { kind: PreludeFn },
    /// Opaque built-in type name (`Stream`).
    OpaqueType { name: &'static str },
    /// IO host native (`open`, `read`, …).
    IoFn { kind: IoBuiltin },
    /// String helper (`format`, `from_bytes`, `to_bytes`).
    StringFn { kind: StringBuiltin },
    /// Thread host native (`spawn`, `send`, …).
    ThreadFn { kind: ThreadBuiltin },
    /// GC host native (`root`, `weak`, …).
    GcFn { kind: GcBuiltin },
    /// Generic pipeline host native (`registry` key for [`HostInvoke`]).
    HostFn {
        surface: &'static str,
        registry: &'static str,
    },
}

impl BuiltinExport {
    pub fn short_name(&self) -> &str {
        match self {
            Self::Enum { name } => name,
            Self::TypeClass { name } => name,
            Self::FfiTag { variant } => variant,
            Self::Fn { kind } => kind.as_str(),
            Self::OpaqueType { name } => name,
            Self::IoFn { kind } => kind.as_str(),
            Self::StringFn { kind } => kind.as_str(),
            Self::ThreadFn { kind } => kind.as_str(),
            Self::GcFn { kind } => kind.as_str(),
            Self::HostFn { surface, .. } => surface,
        }
    }

    pub fn host_registry(&self) -> Option<&'static str> {
        match self {
            Self::HostFn { registry, .. } => Some(registry),
            _ => None,
        }
    }
}

/// Path → exports for compiler virtual modules.
#[derive(Debug, Clone)]
pub struct VirtualModules {
    modules: HashMap<&'static str, Vec<BuiltinExport>>,
}

impl Default for VirtualModules {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualModules {
    pub fn new() -> Self {
        let mut modules: HashMap<&'static str, Vec<BuiltinExport>> = HashMap::default();

        modules.insert(
            PRELUDE_MODULE,
            vec![
                BuiltinExport::Enum {
                    name: common::BUILTIN_OPTION_ENUM,
                },
                BuiltinExport::Enum {
                    name: common::BUILTIN_RESULT_ENUM,
                },
                BuiltinExport::OpaqueType {
                    name: common::BUILTIN_VEC_TYPE,
                },
                BuiltinExport::TypeClass { name: "Iterator" },
                BuiltinExport::TypeClass {
                    name: "IntoIterator",
                },
                BuiltinExport::Fn {
                    kind: PreludeFn::BlackBox,
                },
            ],
        );

        modules.insert(
            PRELUDE_OPS_MODULE,
            vec![
                BuiltinExport::TypeClass { name: "Add" },
                BuiltinExport::TypeClass { name: "Sub" },
                BuiltinExport::TypeClass { name: "Mul" },
                BuiltinExport::TypeClass { name: "Div" },
                BuiltinExport::TypeClass { name: "Neg" },
                BuiltinExport::TypeClass { name: "Rem" },
                BuiltinExport::TypeClass { name: "Pow" },
                BuiltinExport::TypeClass { name: "Num" },
                BuiltinExport::TypeClass { name: "Shl" },
                BuiltinExport::TypeClass { name: "Shr" },
                BuiltinExport::TypeClass { name: "BitAnd" },
                BuiltinExport::TypeClass { name: "BitOr" },
                BuiltinExport::TypeClass { name: "BitXor" },
                BuiltinExport::TypeClass { name: "BitNot" },
                BuiltinExport::TypeClass { name: "Integral" },
                BuiltinExport::TypeClass { name: "Eq" },
                BuiltinExport::TypeClass { name: "Ord" },
                BuiltinExport::TypeClass { name: "Lt" },
                BuiltinExport::TypeClass { name: "Le" },
                BuiltinExport::TypeClass { name: "Gt" },
                BuiltinExport::TypeClass { name: "Ge" },
                BuiltinExport::TypeClass { name: "Show" },
                BuiltinExport::TypeClass { name: "Length" },
                BuiltinExport::TypeClass { name: "Into" },
            ],
        );

        modules.insert(
            FFI_MODULE,
            vec![
                BuiltinExport::Enum {
                    name: common::BUILTIN_FFI_ERROR_ENUM,
                },
                BuiltinExport::Enum {
                    name: common::BUILTIN_FFI_ERROR_KIND_ENUM,
                },
                // `dload`, `declare`, `invoke` and `read_ints` are gone: an
                // `extern` block binds a library when the program compiles,
                // and the coil-ffi package loads one at run time.
            ],
        );

        let ffi_tags: Vec<BuiltinExport> = common::BUILTIN_FFI_TYPE_VARIANTS
            .iter()
            .map(|variant| BuiltinExport::FfiTag { variant })
            .collect();
        modules.insert(FFI_TYPES_MODULE, ffi_tags);

        modules.insert(
            PRELUDE_MATH_MODULE,
            vec![
                BuiltinExport::Fn {
                    kind: PreludeFn::Dot,
                },
                BuiltinExport::Fn {
                    kind: PreludeFn::MatMul,
                },
                BuiltinExport::Fn {
                    kind: PreludeFn::Cross,
                },
                BuiltinExport::Fn {
                    kind: PreludeFn::Matrix,
                },
                BuiltinExport::Fn {
                    kind: PreludeFn::Intersect,
                },
                BuiltinExport::Fn {
                    kind: PreludeFn::Diff,
                },
                BuiltinExport::OpaqueType {
                    name: common::BUILTIN_MATRIX_TYPE,
                },
            ],
        );

        let mut io_exports = vec![
            BuiltinExport::OpaqueType { name: "Stream" },
            BuiltinExport::Enum {
                name: common::BUILTIN_IO_ERROR_ENUM,
            },
        ];
        for kind in IoBuiltin::core() {
            io_exports.push(BuiltinExport::IoFn { kind: *kind });
        }
        io_exports.extend(host_exports(&[
            ("capture_begin", common::IO_CAPTURE_BEGIN_NATIVE),
            ("capture_end", common::IO_CAPTURE_END_NATIVE),
            ("wait_fd", common::IO_WAIT_FD_NATIVE),
            ("wait_handle", common::IO_WAIT_HANDLE_NATIVE),
        ]));
        modules.insert(IO_MODULE, io_exports);

        let mut string_exports = vec![BuiltinExport::Enum {
            name: common::BUILTIN_STRING_ERROR_ENUM,
        }];
        string_exports.extend(StringBuiltin::all().iter().map(|kind| BuiltinExport::StringFn { kind: *kind }));
        modules.insert(STRING_MODULE, string_exports);

        let tcp_exports: Vec<BuiltinExport> = IoBuiltin::tcp()
            .iter()
            .map(|kind| BuiltinExport::IoFn { kind: *kind })
            .collect();
        modules.insert(IO_NET_TCP_MODULE, tcp_exports);

        let udp_exports: Vec<BuiltinExport> = IoBuiltin::udp()
            .iter()
            .map(|kind| BuiltinExport::IoFn { kind: *kind })
            .collect();
        modules.insert(IO_NET_UDP_MODULE, udp_exports);

        let mut thread_exports = vec![
            BuiltinExport::OpaqueType { name: "Thread" },
            BuiltinExport::OpaqueType { name: "Sender" },
            BuiltinExport::OpaqueType { name: "Receiver" },
            BuiltinExport::OpaqueType { name: "Mutex" },
            BuiltinExport::OpaqueType { name: "RwLock" },
            BuiltinExport::Enum {
                name: common::BUILTIN_THREAD_ERROR_ENUM,
            },
            BuiltinExport::Enum {
                name: common::BUILTIN_CHANNEL_ERROR_ENUM,
            },
            BuiltinExport::Enum {
                name: common::BUILTIN_LOCK_ERROR_ENUM,
            },
        ];
        for kind in ThreadBuiltin::all() {
            thread_exports.push(BuiltinExport::ThreadFn { kind: *kind });
        }
        modules.insert(THREAD_MODULE, thread_exports);

        let mut gc_exports = vec![
            BuiltinExport::OpaqueType {
                name: common::BUILTIN_ROOT_TYPE,
            },
            BuiltinExport::OpaqueType {
                name: common::BUILTIN_WEAK_TYPE,
            },
        ];
        for kind in GcBuiltin::all() {
            gc_exports.push(BuiltinExport::GcFn { kind: *kind });
        }
        modules.insert(GC_MODULE, gc_exports);

        fn host_exports(pairs: &[(&'static str, &'static str)]) -> Vec<BuiltinExport> {
            pairs
                .iter()
                .map(|(surface, registry)| BuiltinExport::HostFn { surface, registry })
                .collect()
        }

        modules.insert(
            IO_FS_MODULE,
            host_exports(&[
                ("exists", "fs_exists"),
                ("is_file", "fs_is_file"),
                ("is_dir", "fs_is_dir"),
                ("is_symlink", "fs_is_symlink"),
                ("metadata", "fs_metadata"),
                ("create_dir", "fs_create_dir"),
                ("create_dir_all", "fs_create_dir_all"),
                ("remove_file", "fs_remove_file"),
                ("remove_dir", "fs_remove_dir"),
                ("remove_dir_all", "fs_remove_dir_all"),
                ("rename", "fs_rename"),
                ("copy", "fs_copy"),
                ("read_link", "fs_read_link"),
                ("symlink", "fs_symlink"),
                ("list_dir", "fs_list_dir"),
                ("realpath", "fs_realpath"),
            ]),
        );

        let mut tty_exports = vec![BuiltinExport::Enum {
            name: common::BUILTIN_TTY_ERROR_ENUM,
        }];
        tty_exports.extend(host_exports(&[
            ("is_tty", common::TTY_IS_TTY_NATIVE),
            ("size", common::TTY_SIZE_NATIVE),
            ("enter_raw", common::TTY_ENTER_RAW_NATIVE),
            ("leave_raw", common::TTY_LEAVE_RAW_NATIVE),
            ("is_raw", common::TTY_IS_RAW_NATIVE),
            ("read_timeout", common::TTY_READ_TIMEOUT_NATIVE),
            ("resized", common::TTY_RESIZED_NATIVE),
            ("enable_vt", common::TTY_ENABLE_VT_NATIVE),
        ]));
        modules.insert(IO_TTY_MODULE, tty_exports);

        let mut env_exports = vec![BuiltinExport::Enum {
            name: common::BUILTIN_ENV_ERROR_ENUM,
        }];
        env_exports.extend(host_exports(&[
            ("args", "env_args"),
            ("var", "env_var"),
            ("set_var", "env_set_var"),
            ("remove_var", "env_remove_var"),
            ("cwd", "env_cwd"),
            ("set_cwd", "env_set_cwd"),
            ("exit", "env_exit"),
        ]));
        modules.insert(ENV_MODULE, env_exports);

        modules.insert(
            CLOCK_MODULE,
            host_exports(&[
                ("wall_nanos", common::CLOCK_WALL_NANOS_NATIVE),
                ("mono_nanos", common::CLOCK_MONO_NANOS_NATIVE),
                ("sleep_ms", common::CLOCK_SLEEP_MS_NATIVE),
            ]),
        );

        modules.insert(
            SYMBOL_MODULE,
            vec![
                BuiltinExport::Fn {
                    kind: PreludeFn::FnKey,
                },
                BuiltinExport::HostFn {
                    surface: "next_id",
                    registry: common::SYMBOL_NEXT_ID_NATIVE,
                },
            ],
        );

        modules.insert(
            ENTROPY_MODULE,
            vec![BuiltinExport::HostFn {
                surface: "bytes",
                registry: common::ENTROPY_BYTES_NATIVE,
            }],
        );

        modules.insert(
            KEY_INDEX_MODULE,
            host_exports(&[
                ("table", common::KEY_INDEX_TABLE_NATIVE),
                ("probe", common::KEY_INDEX_PROBE_NATIVE),
                ("insert", common::KEY_INDEX_INSERT_NATIVE),
                ("remove", common::KEY_INDEX_REMOVE_NATIVE),
                ("compact", common::KEY_INDEX_COMPACT_NATIVE),
                ("retain", common::KEY_INDEX_RETAIN_NATIVE),
                ("clear", common::KEY_INDEX_CLEAR_NATIVE),
                ("find", common::KEY_INDEX_FIND_NATIVE),
                ("eq_mode", common::KEY_INDEX_EQ_MODE_NATIVE),
                ("map_table", common::MAP_TABLE_NATIVE),
                ("map_find", common::MAP_FIND_NATIVE),
                ("map_upsert", common::MAP_UPSERT_NATIVE),
                ("map_probe", common::MAP_PROBE_NATIVE),
                ("map_add", common::MAP_ADD_NATIVE),
                ("map_live", common::MAP_LIVE_NATIVE),
                ("map_len", common::MAP_LEN_NATIVE),
                ("map_remove", common::MAP_REMOVE_NATIVE),
                ("map_compact", common::MAP_COMPACT_NATIVE),
                ("map_clear", common::MAP_CLEAR_NATIVE),
                ("map_put", common::MAP_PUT_NATIVE),
                ("word_mode", common::MAP_WORD_MODE_NATIVE),
            ]),
        );

        modules.insert(
            PRELUDE_TASK_MODULE,
            host_exports(&[
                ("task_scope_open", "task_scope_open"),
                ("task_scope_close", "task_scope_close"),
                ("task_scope_error", "task_scope_error"),
                ("task_spawn", "task_spawn"),
                ("task_join", "task_join"),
                ("task_error", "task_error"),
                ("task_sleep", "task_sleep"),
                ("task_yield", "task_yield"),
                ("task_next_frame", "task_next_frame"),
                ("task_cancel", "task_cancel"),
                ("task_shield_enter", "task_shield_enter"),
                ("task_shield_exit", "task_shield_exit"),
                ("task_cond_new", "task_cond_new"),
                ("task_cond_wait", "task_cond_wait"),
                ("task_cond_notify", "task_cond_notify"),
            ]),
        );

        modules.insert(
            PRELUDE_THREAD_MODULE,
            host_exports(&[
                ("lock_acquire", "lock_acquire"),
                ("lock_release", "lock_release"),
                ("lock_load", "lock_load"),
                ("lock_store", "lock_store"),
                ("rw_acquire_read", "rw_acquire_read"),
                ("rw_acquire_write", "rw_acquire_write"),
                ("rw_try_read", "rw_try_read"),
                ("rw_try_write", "rw_try_write"),
                ("rw_release_read", "rw_release_read"),
                ("rw_release_write", "rw_release_write"),
                ("rw_load", "rw_load"),
                ("rw_store", "rw_store"),
                ("freeze", common::THREAD_FREEZE_NATIVE),
                ("atomic_new", common::THREAD_ATOMIC_NEW_NATIVE),
                ("atomic_load", common::THREAD_ATOMIC_LOAD_NATIVE),
                ("atomic_store", common::THREAD_ATOMIC_STORE_NATIVE),
                ("atomic_add", common::THREAD_ATOMIC_ADD_NATIVE),
                ("atomic_swap", common::THREAD_ATOMIC_SWAP_NATIVE),
                ("atomic_cas", common::THREAD_ATOMIC_CAS_NATIVE),
                ("buffer_new", common::THREAD_BUFFER_NEW_NATIVE),
                ("buffer_get", common::THREAD_BUFFER_GET_NATIVE),
                ("buffer_set", common::THREAD_BUFFER_SET_NATIVE),
                ("buffer_fill", common::THREAD_BUFFER_FILL_NATIVE),
                ("buffer_to_vec", common::THREAD_BUFFER_TO_VEC_NATIVE),
                ("buffer_copy_from", common::THREAD_BUFFER_COPY_FROM_NATIVE),
            ]),
        );

        modules.insert(
            PRELUDE_FFI_MODULE,
            host_exports(&[
                ("f32_bits", common::FFI_F32_BITS_NATIVE),
                ("f32_from_bits", common::FFI_F32_FROM_BITS_NATIVE),
            ]),
        );

        modules.insert(PRELUDE_HASH_MODULE, host_exports(&[("combine", common::HASH_COMBINE_NATIVE)]));

        modules.insert(
            PRELUDE_NUM_MODULE,
            host_exports(&[
                ("sqrt", common::NUM_SQRT_NATIVE),
                ("wrapping_add", common::NUM_WRAPPING_ADD_NATIVE),
                ("wrapping_sub", common::NUM_WRAPPING_SUB_NATIVE),
                ("wrapping_mul", common::NUM_WRAPPING_MUL_NATIVE),
                ("wrapping_neg", common::NUM_WRAPPING_NEG_NATIVE),
                ("mul_fits", common::NUM_MUL_FITS_NATIVE),
            ]),
        );

        modules.insert(
            MEM_RAW_MODULE,
            host_exports(&[
                ("load8", common::MEM_LOAD8_NATIVE),
                ("load16", common::MEM_LOAD16_NATIVE),
                ("load32", common::MEM_LOAD32_NATIVE),
                ("load64", common::MEM_LOAD64_NATIVE),
                ("store8", common::MEM_STORE8_NATIVE),
                ("store16", common::MEM_STORE16_NATIVE),
                ("store32", common::MEM_STORE32_NATIVE),
                ("store64", common::MEM_STORE64_NATIVE),
                ("cas64", common::MEM_CAS64_NATIVE),
                ("fetch_add64", common::MEM_FETCH_ADD64_NATIVE),
                ("copy", common::MEM_COPY_NATIVE),
                ("heap", common::MEM_HEAP_NATIVE),
                ("shares", common::MEM_SHARES_NATIVE),
                ("cyclic", common::MEM_CYCLIC_NATIVE),
                ("layout", common::MEM_LAYOUT_NATIVE),
            ]),
        );

        modules.insert(
            MEM_COUNTING_MODULE,
            host_exports(&[
                ("count_shared", common::MEM_COUNT_SHARED_NATIVE),
                ("release_last", common::MEM_RELEASE_LAST_NATIVE),
                ("release_word", common::MEM_RELEASE_WORD_NATIVE),
                ("release_tree", common::MEM_RELEASE_TREE_NATIVE),
                ("counters", common::MEM_COUNTERS_NATIVE),
                ("bumps", common::MEM_BUMPS_NATIVE),
            ]),
        );

        modules.insert(
            MEM_REGION_MODULE,
            host_exports(&[
                ("enter", common::MEM_REGION_ENTER_NATIVE),
                ("exit", common::MEM_REGION_EXIT_NATIVE),
                ("refill", common::MEM_REGION_REFILL_NATIVE),
            ]),
        );

        modules.insert(
            "mem::host",
            host_exports(&[
                ("available", common::MEM_HOST_AVAILABLE_NATIVE),
                ("alloc", common::MEM_HOST_ALLOC_NATIVE),
                ("resize", common::MEM_HOST_RESIZE_NATIVE),
                ("free", common::MEM_HOST_FREE_NATIVE),
            ]),
        );
        modules.insert(
            MEM_OS_MODULE,
            host_exports(&[
                ("map", common::MEM_OS_MAP_NATIVE),
                ("unmap", common::MEM_OS_UNMAP_NATIVE),
                ("release", common::MEM_OS_RELEASE_NATIVE),
                ("protect", common::MEM_OS_PROTECT_NATIVE),
                ("page_size", common::MEM_OS_PAGE_SIZE_NATIVE),
            ]),
        );

        modules.insert(
            PRELUDE_PROCESS_MODULE,
            host_exports(&[
                ("process_spawn", common::PROCESS_SPAWN_NATIVE),
                ("process_take_pipe", common::PROCESS_TAKE_PIPE_NATIVE),
                ("process_wait", common::PROCESS_WAIT_NATIVE),
                ("process_try_wait", common::PROCESS_TRY_WAIT_NATIVE),
                ("process_output", common::PROCESS_OUTPUT_NATIVE),
                ("process_kill", common::PROCESS_KILL_NATIVE),
                ("process_signal", common::PROCESS_SIGNAL_NATIVE),
                ("process_pid", common::PROCESS_PID_NATIVE),
                ("process_release", common::PROCESS_RELEASE_NATIVE),
            ]),
        );

        modules.insert(
            PRELUDE_SIGNAL_MODULE,
            host_exports(&[
                ("signal_on", common::SIGNAL_ON_NATIVE),
                ("signal_remove", common::SIGNAL_REMOVE_NATIVE),
                ("signal_stopping", common::SIGNAL_STOPPING_NATIVE),
                ("signal_number", common::SIGNAL_NUMBER_NATIVE),
                ("signal_disposition", common::SIGNAL_DISPOSITION_NATIVE),
            ]),
        );

        Self { modules }
    }

    /// True when `module_path` is a known virtual module (`"prelude"`, `"ffi::types"`, …).
    /// Every `(module path, export)` pair, in no particular order.
    pub fn all_exports(&self) -> impl Iterator<Item = (&'static str, &BuiltinExport)> {
        self.modules
            .iter()
            .flat_map(|(path, exports)| exports.iter().map(move |e| (*path, e)))
    }

    /// Resolve a concrete `use path::name` (not glob) against virtual modules.
    ///
    /// `path` is the directory segments; `name` is the last segment (item).
    /// For `use prelude::ops::Eq`, path=`["prelude","ops"]`, name=`"Eq"`.
    pub fn resolve_item(&self, path: &[String], name: &str) -> Option<BuiltinExport> {
        if name == "*" {
            return None;
        }
        let module = path.join("::");
        self.modules
            .get(module.as_str())?
            .iter()
            .find(|e| e.short_name() == name)
            .cloned()
    }

    /// Resolve `use module::*` — returns every export of that module.
    pub fn resolve_glob(&self, path: &[String]) -> Option<&[BuiltinExport]> {
        let module = path.join("::");
        self.modules.get(module.as_str()).map(|v| v.as_slice())
    }

    /// True when this `use` targets a virtual module (concrete or glob).
    ///
    /// A name a virtual module no longer exports: the help naming its
    /// replacement, for the `use` that still imports it.
    pub fn removed_item(path: &[String], name: &str) -> Option<&'static str> {
        match (path.join("::").as_str(), name) {
            ("io", "from_bytes") => Some("`from_bytes` is in the `string` module: `use string::{from_bytes};`"),
            ("io", "to_bytes") => Some("`to_bytes` is in the `string` module: `use string::{to_bytes};`"),
            ("io", "attach" | "park") => Some(REMOVED_ATTACH_HELP),
            ("prelude::math", "pow") => Some(REMOVED_POW_HELP),
            ("prelude::math", "rem") => Some(REMOVED_REM_HELP),
            ("prelude::math", name) if REMOVED_MATH_FNS.contains(&name) => Some(REMOVED_MATH_HELP),
            ("ffi", "dload" | "declare" | "invoke" | "read_ints") => Some(REMOVED_FFI_HELP),
            _ => None,
        }
    }

    /// Used by the pipeline to skip disk discovery.
    pub fn resolves_use(&self, path: &[String], name: &str) -> bool {
        if name == "*" {
            self.resolve_glob(path).is_some()
        } else {
            self.resolve_item(path, name).is_some()
        }
    }

    /// Exports injected into every file (implicit
    /// `use prelude::*; use prelude::ops::*; use prelude::math::*;`).
    pub fn prelude_exports(&self) -> Vec<BuiltinExport> {
        let mut out = Vec::new();
        for module in [PRELUDE_MODULE, PRELUDE_OPS_MODULE, PRELUDE_MATH_MODULE] {
            if let Some(e) = self.modules.get(module) {
                out.extend(e.iter().cloned());
            }
        }
        out
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prelude_exports_option_result_and_ops() {
        let vm = VirtualModules::new();
        let exports = vm.prelude_exports();
        assert!(
            exports
                .iter()
                .any(|e| matches!(e, BuiltinExport::Enum { name: "Option" }))
        );
        assert!(
            exports
                .iter()
                .any(|e| matches!(e, BuiltinExport::TypeClass { name: "Eq" }))
        );
        assert!(
            exports
                .iter()
                .any(|e| matches!(e, BuiltinExport::TypeClass { name: "Into" }))
        );
        assert!(exports.iter().any(|e| matches!(
            e,
            BuiltinExport::Fn {
                kind: PreludeFn::Dot
            }
        )));
        let math = ["prelude".to_string(), "math".to_string()];
        for removed in ["pow", "rem"].iter().chain(REMOVED_MATH_FNS) {
            assert!(PreludeFn::from_name(removed).is_none());
            assert!(vm.resolve_item(&math, removed).is_none());
            assert!(VirtualModules::removed_item(&math, removed).is_some());
        }
    }

    #[test]
    fn ffi_types_glob_lists_tags() {
        let vm = VirtualModules::new();
        let tags = vm
            .resolve_glob(&["ffi".into(), "types".into()])
            .expect("ffi::types");
        assert!(
            tags.iter()
                .any(|e| matches!(e, BuiltinExport::FfiTag { variant: "Int" }))
        );
        assert!(
            tags.iter()
                .any(|e| matches!(e, BuiltinExport::FfiTag { variant: "Ptr" }))
        );
    }

    #[test]
    fn ffi_runtime_calls_are_gone() {
        // `extern` blocks replaced `ffi::dload` / `declare` / `invoke` (#2904).
        let vm = VirtualModules::new();
        for name in ["dload", "declare", "invoke", "read_ints"] {
            assert!(vm.resolve_item(&["ffi".into()], name).is_none(), "ffi::{name}");
        }
    }

    #[test]
    fn io_net_udp_exports_short_names_not_prefixed() {
        let vm = VirtualModules::new();
        let exports = vm
            .resolve_glob(&["io".into(), "net".into(), "udp".into()])
            .expect("io::net::udp");
        assert!(exports.iter().any(|e| e.short_name() == "bind"));
        assert!(exports.iter().any(|e| e.short_name() == "send_to"));
        assert!(exports.iter().any(|e| e.short_name() == "recv_from"));
        assert!(!exports.iter().any(|e| e.short_name() == "recv_from_wait"));
        assert!(!exports.iter().any(|e| e.short_name() == "udp_bind"));

        let bind = vm
            .resolve_item(&["io".into(), "net".into(), "udp".into()], "bind")
            .expect("io::net::udp::bind");
        assert_eq!(
            bind,
            BuiltinExport::IoFn {
                kind: IoBuiltin::UdpBind
            }
        );
        assert_eq!(IoBuiltin::UdpBind.native_name(), "udp_bind");
        assert_eq!(IoBuiltin::TcpConnect.as_str(), "connect");
        assert_eq!(IoBuiltin::TcpConnect.native_name(), "tcp_connect");
        assert_eq!(
            IoBuiltin::TcpConnectTimeout.native_name(),
            "tcp_connect_timeout"
        );
        assert_eq!(IoBuiltin::TcpPeerAddr.as_str(), "peer_addr");
        assert_eq!(IoBuiltin::TcpSetNodelay.native_name(), "tcp_set_nodelay");
    }

    #[test]
    fn io_net_tls_is_not_a_virtual_module() {
        let vm = VirtualModules::new();
        assert!(
            vm.resolve_glob(&["io".into(), "net".into(), "tls".into()])
                .is_none()
        );
        assert!(
            vm.resolve_glob(&["io".into(), "net".into(), "tls".into(), "client".into()])
                .is_none()
        );
        assert!(
            vm.resolve_glob(&["io".into(), "net".into(), "tls".into(), "server".into()])
                .is_none()
        );
        assert!(!vm.resolves_use(&["io".into(), "net".into(), "tls".into()], "alpn_protocol"));
        assert!(!vm.resolves_use(
            &["io".into(), "net".into(), "tls".into(), "client".into()],
            "enable"
        ));
        assert!(!vm.resolves_use(&["tls".into()], "client"));
        assert!(vm.resolve_item(&["tls".into()], "client").is_none());
    }

    #[test]
    fn io_tls_leftover_is_not_a_virtual_module() {
        let vm = VirtualModules::new();
        assert!(vm.resolve_glob(&["io".into(), "__tls".into()]).is_none());
        assert!(
            vm.resolve_glob(&["io".into(), "__tls".into(), "client".into()])
                .is_none()
        );
        assert!(
            vm.resolve_glob(&["io".into(), "__tls".into(), "server".into()])
                .is_none()
        );
        assert!(!vm.resolves_use(&["io".into(), "__tls".into()], "alpn_protocol"));
        assert!(!vm.resolves_use(&["io".into(), "__tls".into(), "client".into()], "enable"));
        assert!(
            vm.resolve_item(&["io".into(), "__tls".into(), "client".into()], "enable")
                .is_none()
        );
    }

    #[test]
    fn io_glob_excludes_net_helpers() {
        let vm = VirtualModules::new();
        let exports = vm.resolve_glob(&["io".into()]).expect("io");
        assert!(exports.iter().any(|e| e.short_name() == "open"));
        assert!(!exports.iter().any(|e| e.short_name() == "from_bytes"));
        assert!(!exports.iter().any(|e| e.short_name() == "to_bytes"));
        assert!(VirtualModules::removed_item(&["io".into()], "from_bytes").is_some_and(|h| h.contains("use string::{from_bytes};")));
        assert!(exports.iter().any(|e| e.short_name() == "await_readable"));
        assert!(exports.iter().any(|e| e.short_name() == "wait_readable"));
        assert!(exports.iter().any(|e| e.short_name() == "wait_writable"));
        assert_eq!(
            IoBuiltin::WaitReadable.native_name(),
            IoBuiltin::AwaitReadable.native_name()
        );
        assert!(exports.iter().any(|e| e.short_name() == "wait_ready"));
        assert!(exports.iter().any(|e| e.short_name() == "write_from"));
        assert!(!exports.iter().any(|e| e.short_name() == "attach"));
        assert!(!exports.iter().any(|e| e.short_name() == "park"));
        assert!(VirtualModules::removed_item(&["io".into()], "attach").is_some_and(|h| h.contains("io::Read")));
        assert!(!exports.iter().any(|e| e.short_name() == "write_all"));
        assert!(!exports.iter().any(|e| e.short_name() == "set_read_timeout"));
        assert!(
            !exports
                .iter()
                .any(|e| e.short_name() == "set_write_timeout")
        );
        assert!(!exports.iter().any(|e| e.short_name() == "bind"));
        assert!(!exports.iter().any(|e| e.short_name() == "listen"));
        assert!(!exports.iter().any(|e| e.short_name() == "enable"));
        assert!(!exports.iter().any(|e| e.short_name() == "alpn_protocol"));
        let tcp_path = ["io".into(), "net".into(), "tcp".into()];
        assert!(vm.resolves_use(&tcp_path, "*"));
        assert!(vm.resolves_use(&tcp_path, "connect_timeout"));
        assert!(!vm.resolves_use(&tcp_path, "accept_wait"));
        assert!(!vm.resolves_use(&tcp_path, "accept_wait_timeout"));
        assert!(vm.resolves_use(&tcp_path, "peer_addr"));
        assert!(vm.resolves_use(&tcp_path, "local_addr"));
        assert!(vm.resolves_use(&tcp_path, "set_nodelay"));
        assert!(vm.resolves_use(&tcp_path, "shutdown"));
    }

    #[test]
    fn string_exports_format_and_byte_helpers() {
        let vm = VirtualModules::new();
        let exports = vm.resolve_glob(&["string".into()]).expect("string");
        assert!(exports.iter().any(|e| e.short_name() == "format"));
        assert!(exports.iter().any(|e| e.short_name() == "from_bytes"));
        assert!(exports.iter().any(|e| e.short_name() == "to_bytes"));

        let format = vm
            .resolve_item(&["string".into()], "format")
            .expect("string::format");
        assert_eq!(
            format,
            BuiltinExport::StringFn {
                kind: StringBuiltin::Format
            }
        );
        assert_eq!(StringBuiltin::FromBytes.native_name(), Some("from_bytes"));
        assert_eq!(StringBuiltin::ToBytes.native_name(), Some("to_bytes"));
    }

    #[test]
    fn resolves_use_detects_virtual_paths() {
        let vm = VirtualModules::new();
        assert!(vm.resolves_use(&["prelude".into(), "ops".into()], "Eq"));
        assert!(vm.resolves_use(&["ffi".into(), "types".into()], "*"));
        assert!(!vm.resolves_use(&["foo".into()], "sadge"));
    }

    #[test]
    fn resolves_time_fs_env_crypto_exports() {
        let vm = VirtualModules::new();
        assert!(!vm.resolves_use(&["time".into()], "*"));
        assert!(vm.resolves_use(&["io".into(), "fs".into()], "*"));
        assert!(vm.resolves_use(&["env".into()], "*"));
        assert!(vm.resolves_use(&["clock".into()], "*"));
        assert!(!vm.resolves_use(&["crypto".into()], "*"));

        assert!(vm.resolve_item(&["time".into()], "epoch").is_none());
        assert!(vm.resolve_item(&["time".into()], "Instant").is_none());
        assert!(vm.resolve_item(&["time".into()], "TimeError").is_none());
        assert!(matches!(
            vm.resolve_item(&["io".into(), "fs".into()], "exists"),
            Some(BuiltinExport::HostFn {
                surface: "exists",
                registry: "fs_exists"
            })
        ));
        assert!(matches!(
            vm.resolve_item(&["env".into()], "var"),
            Some(BuiltinExport::HostFn {
                surface: "var",
                registry: "env_var"
            })
        ));
        assert!(matches!(
            vm.resolve_item(&["clock".into()], "wall_nanos"),
            Some(BuiltinExport::HostFn {
                surface: "wall_nanos",
                registry: "clock_wall_nanos"
            })
        ));
        assert!(matches!(
            vm.resolve_item(&["clock".into()], "mono_nanos"),
            Some(BuiltinExport::HostFn {
                surface: "mono_nanos",
                registry: "clock_mono_nanos"
            })
        ));
        assert!(matches!(
            vm.resolve_item(&["clock".into()], "sleep_ms"),
            Some(BuiltinExport::HostFn {
                surface: "sleep_ms",
                registry: "clock_sleep_ms"
            })
        ));
        assert!(vm.resolve_item(&["crypto".into()], "sha256").is_none());
        assert!(!vm.resolves_use(&["regex".into()], "*"));
        assert!(vm.resolve_item(&["regex".into()], "compile").is_none());
        assert!(!vm.resolves_use(
            &["io".into(), "net".into(), "tls".into(), "client".into()],
            "enable"
        ));
        assert!(
            vm.resolve_item(
                &["io".into(), "net".into(), "tls".into(), "client".into()],
                "enable"
            )
            .is_none()
        );
        assert!(!vm.resolves_use(&["tls".into()], "*"));
        assert!(vm.resolves_use(&["gc".into()], "*"));
        assert!(matches!(
            vm.resolve_item(&["gc".into()], "root"),
            Some(BuiltinExport::GcFn {
                kind: GcBuiltin::Root
            })
        ));
        assert!(
            vm.resolve_glob(&["gc".into()])
                .expect("gc")
                .iter()
                .any(|e| e.short_name() == "Root")
        );
        assert!(
            vm.resolve_glob(&["gc".into()])
                .expect("gc")
                .iter()
                .any(|e| e.short_name() == "Weak")
        );
    }
}

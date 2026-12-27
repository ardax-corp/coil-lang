//! User-defined derives, attribute macros and function-style macros.
//!
//! A macro is ordinary coil that runs at compile time. `derive Name(TypeDecl t)`,
//! `attr name(FnDecl f, …)` / `attr name(TypeDecl t, …)` and
//! `macro name(Expr a, …)` are lowered to plain functions ([`lower`]); `quote`
//! templates become string building on the embedded `macro` module
//! ([`MACRO_SOURCE`]).
//!
//! Using one (`#[derive(Name)]`, `#[name(...)]`, `name!(…)`) records a
//! [`PendingMacro`] during attribute expansion. After discovery the pipeline
//! compiles each providing module into an expansion program, runs it through
//! a [`MacroHost`] (the runtime, with no host access and a step budget), re-parses
//! the returned source and splices it next to (derive) or in place of
//! (attribute, call) the use. See `docs/internals/macros.md`.

pub mod encode;
pub mod lower;

use std::ops::Range;
use std::path::{Path, PathBuf};


/// Module path of the embedded declaration model (`use macro::{TypeDecl, Code}`).
pub const MACRO_MODULE: &str = "macro";

/// Source of the embedded `macro` module.
pub const MACRO_SOURCE: &str = include_str!("../prelude/macro.coil");

/// Module path of the built-in derives (`Show`, `Eq`, …), always in scope.
/// Not under `prelude::`, which is the compiler's virtual module.
pub const DERIVE_MODULE: &str = "derive";

/// Source of the built-in derives.
pub const DERIVE_SOURCE: &str = include_str!("../prelude/derive.coil");

/// Module path of the embedded task API (`use task::{scope, Scope, Task}`).
pub const TASK_MODULE: &str = "task";

/// Source of the embedded `task` module.
pub const TASK_SOURCE: &str = include_str!("../prelude/task.coil");

/// Module path of the embedded child-process API (`use process::{Command, exec}`).
pub const PROCESS_MODULE: &str = "process";

/// Source of the embedded `process` module.
pub const PROCESS_SOURCE: &str = include_str!("../prelude/process.coil");

/// Portable float operations and explicit CPU backend selection.
pub const SIMD_MODULE: &str = "simd";
pub const SIMD_SOURCE: &str = include_str!("../prelude/simd.coil");

/// Module path of the embedded signal API (`use signal::{Signal, Action}`).
pub const SIGNAL_MODULE: &str = "signal";

/// Source of the embedded `signal` module.
pub const SIGNAL_SOURCE: &str = include_str!("../prelude/signal.coil");

/// Module path of the embedded property-test values (`use arbitrary::{Arbitrary, Gen}`).
pub const ARBITRARY_MODULE: &str = "arbitrary";

/// Source of the embedded `arbitrary` module.
pub const ARBITRARY_SOURCE: &str = include_str!("../prelude/arbitrary.coil");

/// Module path of the always-included core prelude (`Option`, `Result`
/// and their methods). Every program depends on it.
pub const CORE_MODULE: &str = "core";

/// Source of the embedded `core` module.
pub const CORE_SOURCE: &str = include_str!("../prelude/core.coil");

/// Module path of the embedded `FORMAT` renderer, in Coil. Every program
/// depends on it, as on [`CORE_MODULE`]: direct MIR lowers a `format` to
/// calls of its functions (`mir::from_hir`'s `format`).
pub const FMT_RENDER_MODULE: &str = "string::formatting";

/// Source of the embedded `string::formatting` module.
pub const FMT_RENDER_SOURCE: &str = include_str!("../prelude/string/formatting.coil");

/// Module path of the embedded `thread::with_lock` family, in Coil over
/// the `prelude::thread` lock primitives.
pub const THREAD_LOCKS_MODULE: &str = "thread_locks";

/// Source of the embedded `thread_locks` module.
pub const THREAD_LOCKS_SOURCE: &str = include_str!("../prelude/thread_locks.coil");

/// The `thread` names [`THREAD_LOCKS_MODULE`] defines: a `use thread::x`
/// of one is a `use thread_locks::x` ([`forward_thread_uses`]).
pub const THREAD_LOCKS_FNS: &[&str] = &["with_lock", "with_read", "with_write", "try_read", "try_write", "Shared", "Atomic", "SharedBuffer", "BufferElement"];

/// Public memory strategy contract, alongside the mem::raw and mem::os natives.
pub const MEM_MODULE: &str = "mem";

pub fn mem_module_path() -> PathBuf {
    PathBuf::from("<coil>/mem.coil")
}

/// Module path of the counting strategy's inline hooks
/// (`docs/internals/memory-strategy.md`, step 3a): `retain` and `release`,
/// which native code emits in place of each count change.
pub const MEM_RC_MODULE: &str = "mem_rc";

/// The bodies of [`MEM_RC_MODULE`] native code emits: an increment's hook,
/// a decrement's, then a young object's allocation, and the last owner's
/// release and its young enum tree's, which native code calls out of
/// line.
pub const MEM_RC_HOOKS: [&str; 5] = ["mem_rc::retain", "mem_rc::release", "mem_rc::alloc", "mem_rc::last", "mem_rc::tree"];

/// Stack hooks shared by all built-in strategies.
pub const STACK_HOOKS: [&str; 2] = ["mem_rc::stack", "mem_rc::free_stack"];

/// Module path of the arena strategy's inline hooks (step 4a): the
/// counting strategy's `retain` and `release`, and an `alloc` that only
/// bumps.
pub const MEM_ARENA_MODULE: &str = "mem_arena";

/// The bodies of [`MEM_ARENA_MODULE`] native code emits, as
/// [`MEM_RC_HOOKS`].
pub const MEM_ARENA_HOOKS: [&str; 5] = ["mem_arena::retain", "mem_arena::release", "mem_arena::alloc", "mem_arena::last", "mem_arena::tree"];

/// Module path of the tracing collector's inline hooks (step 5a): the
/// arena's, under a name of their own, so native code that emits them
/// knows the objects it makes are the collector's.
pub const MEM_GC_MODULE: &str = "mem_gc";

/// The bodies of [`MEM_GC_MODULE`] native code emits, as [`MEM_RC_HOOKS`].
pub const MEM_GC_HOOKS: [&str; 5] = ["mem_gc::retain", "mem_gc::release", "mem_gc::alloc", "mem_gc::last", "mem_gc::tree"];

/// Module path of a region's allocation hook (step 4c): native code emits
/// its `alloc` for the body of a `#[memory(Arena)] region { }` in a
/// counting program.
pub const MEM_REGION_MODULE: &str = "mem_region";

/// The region's `alloc` hook ([`MEM_REGION_MODULE`]).
pub const MEM_REGION_ALLOC: &str = "mem_region::alloc";

/// Module path of the slab written in Coil
/// (`docs/internals/memory-in-coil.md`, step 9): bodies native code
/// compiles as the strategy's entries the runtime calls.
pub const MEM_SLAB_MODULE: &str = "mem::slab";

pub use common::SLAB_HOOKS;

/// The hooks native code emits for a program under `memory`: the
/// counting strategy's but under the arena. A strategy that counts
/// nothing emits no count change and allocates through the counting
/// strategy's `alloc`.
pub fn memory_hooks(memory: common::MemoryStrategy) -> [&'static str; 5] {
    match memory {
        common::MemoryStrategy::Arena => MEM_ARENA_HOOKS,
        common::MemoryStrategy::MarkSweep => MEM_GC_HOOKS,
        common::MemoryStrategy::Counting | common::MemoryStrategy::NoFree => MEM_RC_HOOKS,
    }
}

/// Count hooks compete for the same native entries. Slab, region and
/// stack hooks are independent of this choice.
pub fn is_count_hook(name: &str) -> bool {
    MEM_RC_HOOKS.contains(&name) || MEM_ARENA_HOOKS.contains(&name) || MEM_GC_HOOKS.contains(&name)
}

/// Whether `name` is a strategy's hook: a body native code emits in place
/// and no body calls.
pub fn is_memory_hook(name: &str) -> bool {
    STACK_HOOKS.contains(&name) || is_count_hook(name) || name == MEM_REGION_ALLOC || SLAB_HOOKS.contains(&name) || common::is_runtime_body(name)
}

/// `src` with each `LAYOUT_<name>` written as `layout(index)`
/// (`common::memory_layout`), so the hooks read the layout of the runtime
/// that runs them.
fn with_layout(src: &str) -> String {
    use common::memory_layout as l;
    let mut src = src.to_string();
    // Longest names first, so none is cut short by another it starts with.
    let mut names: Vec<(usize, &str)> = l::NAMES.iter().copied().enumerate().collect();
    names.sort_by_key(|(_, n)| std::cmp::Reverse(n.len()));
    for (k, name) in names {
        src = src.replace(&format!("LAYOUT_{name}"), &format!("layout({k})"));
    }
    src
}

/// Shared with the machine build's nursery and counted release tables.
#[doc(hidden)]
pub const STRING_RELEASE_SOURCE: &str = include_str!("../mir/string_release.coil");

/// Compile the no-links, last-owner inline row once when preparing the
/// embedded hook. The selected operand is a layout query, so cached MIR
/// still gets its actual tag from the executing machine. A deferred row
/// uses an impossible byte tag, leaving the shared-view path intact.
fn counting_source(policy: &str) -> String {
    let facts = [("LIVE", 0), ("WEAK", 0), ("INTERNED", 0), ("INLINE", 1)];
    let tag = match crate::bootstrap_int_constant(policy, &facts, "DIRECT") {
        Some(3) => "LAYOUT_STRING_INLINE_TAG",
        Some(0) => "256",
        _ => panic!("invalid direct string release"),
    };
    with_layout(&include_str!("../prelude/mem_rc.coil").replace("DIRECT_INLINE_TAG", tag))
}

/// Source of the embedded [`MEM_RC_MODULE`]: Coil over `mem::raw`
/// ([`with_layout`]).
pub fn mem_rc_source() -> &'static str {
    static SOURCE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| counting_source(STRING_RELEASE_SOURCE));
    SOURCE.as_str()
}

/// Pseudo path of the embedded [`MEM_RC_MODULE`].
pub fn mem_rc_module_path() -> PathBuf {
    PathBuf::from("<coil>/mem_rc.coil")
}

/// Source of the embedded [`MEM_ARENA_MODULE`] ([`with_layout`]).
pub fn mem_arena_source() -> &'static str {
    static SOURCE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| with_layout(include_str!("../prelude/mem_arena.coil")));
    SOURCE.as_str()
}

/// Pseudo path of the embedded [`MEM_ARENA_MODULE`].
pub fn mem_arena_module_path() -> PathBuf {
    PathBuf::from("<coil>/mem_arena.coil")
}

/// Source of the embedded [`MEM_GC_MODULE`] ([`with_layout`]).
pub fn mem_gc_source() -> &'static str {
    static SOURCE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| with_layout(include_str!("../prelude/mem_gc.coil")));
    SOURCE.as_str()
}

/// Pseudo path of the embedded [`MEM_GC_MODULE`].
pub fn mem_gc_module_path() -> PathBuf {
    PathBuf::from("<coil>/mem_gc.coil")
}

/// Source of the embedded [`MEM_REGION_MODULE`] ([`with_layout`]).
pub fn mem_region_source() -> &'static str {
    static SOURCE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| with_layout(include_str!("../prelude/mem_region.coil")));
    SOURCE.as_str()
}

/// Pseudo path of the embedded [`MEM_REGION_MODULE`].
pub fn mem_region_module_path() -> PathBuf {
    PathBuf::from("<coil>/mem_region.coil")
}

/// Source of the embedded [`MEM_SLAB_MODULE`] ([`with_layout`]).
pub fn mem_slab_source() -> &'static str {
    static SOURCE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| with_layout(include_str!("../prelude/mem/slab.coil")));
    SOURCE.as_str()
}

/// Pseudo path of the embedded [`MEM_SLAB_MODULE`].
pub fn mem_slab_module_path() -> PathBuf {
    PathBuf::from("<coil>/mem/slab.coil")
}

/// Module path of the embedded runtime written in Coil
/// (docs/internals/coil-runtime-aot.md): the bodies of
/// [`common::RUNTIME_ENTRIES`]. Only a program built to run on it
/// takes it in ([`crate::mir::coil_runtime`]).
pub const RT_MODULE: &str = "coil_rt";

/// Source of the embedded [`RT_MODULE`] ([`with_layout`]), each
/// `MSG_<name>` written as the index of its text
/// ([`common::RUNTIME_TEXTS`]).
pub fn rt_source() -> &'static str {
    if let Some(flags) = RT_FLAGS.with_borrow(|f| (!f.is_empty()).then(|| f.clone())) {
        return hooked_source(&flags);
    }
    plain_source()
}

/// [`rt_source`] with no flag on.
fn plain_source() -> &'static str {
    static SOURCE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let mut src = with_layout(include_str!("../prelude/rt.coil"));
        let mut names: Vec<(usize, &str)> = common::RUNTIME_TEXTS.iter().map(|(n, _)| *n).enumerate().collect();
        names.sort_by_key(|(_, n)| std::cmp::Reverse(n.len()));
        for (k, name) in names {
            src = src.replace(&format!("MSG_{name}"), &k.to_string());
        }
        // `layout(which)` is a constant of the build, so an entry read by a
        // number only the program knows takes a function of them all; an
        // unknown one is -1, as `machine::layout_value` says.
        src.push_str("\n#[no_alloc]\nfn layout_value(int i) -> int {\n");
        for k in 0..common::memory_layout::ENTRIES {
            src.push_str(&format!("    if i == {k} {{ return layout({k}); }}\n"));
        }
        src.push_str("    return -1;\n}\n");
        src
    });
    SOURCE.as_str()
}

/// The strategy hooks a program may replace on the runtime written in Coil,
/// each with the constant of [`RT_MODULE`] that turns its call on. The
/// other hooks do steps of the Rust slab that runtime has not: its old
/// space, and the walks that give empty pages back.
pub const RT_HOOKS: [(&str, &str); 11] = [
    ("alloc", "HOOK_ALLOC"),
    ("take_young", "HOOK_TAKE"),
    ("free_young", "HOOK_GIVE"),
    ("refill", "HOOK_REFILL"),
    ("alloc_bytes", "HOOK_BYTES"),
    ("realloc_bytes", "HOOK_BYTES"),
    ("free_bytes", "HOOK_BYTES"),
    ("stack", "HOOK_STACK"),
    ("free_stack", "HOOK_STACK"),
    ("cycle_keep", "HOOK_KEEP"),
    ("cycle_walk", "HOOK_WALK"),
];

std::thread_local! {
    /// [`rt_source`] with the program's constants set ([`set_rt_strategy`]).
    static RT_FLAGS: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

static RT_COUNT_CHECK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Compile the runtime written in Coil with its check of the counts at the
/// program's end (`COUNT_CHECK` in `rt.coil`), from the next
/// [`set_rt_strategy`] on.
pub fn set_rt_count_check(on: bool) {
    RT_COUNT_CHECK.store(on, std::sync::atomic::Ordering::Relaxed);
}

static RT_LEAK_CHECK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Compile the runtime with its report of the objects the counts left at
/// the program's end (`LEAK_CHECK` in `rt.coil`), from the next
/// [`set_rt_strategy`] on. A strategy that does not count every object
/// frees them another way and has none.
pub fn set_rt_leak_check(on: bool) {
    RT_LEAK_CHECK.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// The runtime this thread compiles next is for a program under `memory`
/// and calls its strategy's `hooks` (their qualified names, [`RT_HOOKS`]).
/// A `library`'s heap may be the host's memory.
pub fn set_rt_strategy(memory: common::MemoryStrategy, hooks: &[&str], library: bool) {
    let policy = crate::bootstrap_memory_capabilities(memory);
    let mut on: Vec<&str> = RT_HOOKS.iter().filter(|(name, _)| hooks.iter().any(|h| h.rsplit("::").next() == Some(name))).map(|(_, flag)| *flag).collect();
    on.dedup();
    if RT_COUNT_CHECK.load(std::sync::atomic::Ordering::Relaxed) {
        on.push("COUNT_CHECK");
    }
    if policy.counts_all && RT_LEAK_CHECK.load(std::sync::atomic::Ordering::Relaxed) {
        on.push("LEAK_CHECK");
    }
    if !policy.counts {
        on.push("KEEPS_ALL");
    }
    if !policy.collects {
        on.push("NO_COLLECT");
    }
    // What such a strategy keeps goes with the job that made it. A strategy
    // that hands out the slots itself knows no job.
    if !policy.counts_all && !policy.traces && !on.iter().any(|flag| matches!(*flag, "HOOK_ALLOC" | "HOOK_TAKE" | "HOOK_GIVE")) {
        on.push("JOB_HEAPS");
    }
    if library {
        on.push("HOST_CHUNKS");
    }
    RT_FLAGS.set(on);
}

/// The constants [`set_rt_strategy`] turned on, which with the build of the
/// compiler say what [`rt_source`] is.
pub fn rt_flags() -> Vec<&'static str> {
    RT_FLAGS.with_borrow(Clone::clone)
}

/// [`rt_source`] with `flags` on.
fn hooked_source(flags: &[&'static str]) -> &'static str {
    /// One package has one strategy, and a test a few.
    static MADE: std::sync::Mutex<Vec<(Vec<&'static str>, &'static str)>> = std::sync::Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, src)) = made.iter().find(|(f, _)| f == flags) {
        return src;
    }
    let mut src = plain_source().to_string();
    for flag in flags {
        let off = format!("const {flag} = false;");
        assert!(src.contains(&off), "`coil_rt` has no `{flag}`");
        src = src.replacen(&off, &format!("const {flag} = true;"), 1);
    }
    let src: &'static str = Box::leak(src.into_boxed_str());
    made.push((flags.to_vec(), src));
    src
}

/// Pseudo path of the embedded [`RT_MODULE`].
pub fn rt_module_path() -> PathBuf {
    PathBuf::from("<coil>/coil_rt.coil")
}

/// Module path of the embedded `ffi::types::Float32Buf`, in Coil over the
/// `prelude::ffi` float-bit natives.
pub const FFI_BUFFERS_MODULE: &str = "ffi_buffers";

/// Source of the embedded `ffi_buffers` module.
pub const FFI_BUFFERS_SOURCE: &str = include_str!("../prelude/ffi_buffers.coil");

/// The `ffi::types` names [`FFI_BUFFERS_MODULE`] defines: a `use
/// ffi::types::x` of one is a `use ffi_buffers::x` ([`forward_thread_uses`]).
pub const FFI_BUFFERS_TYPES: &[&str] = &["Float32Buf"];

/// Module path of the embedded `io::Read` / `io::Write` / `io::Close`
/// traits and `Stream`'s impls of them, in Coil. Every program that uses
/// `io` depends on it.
pub const STREAM_IO_MODULE: &str = "stream_io";

/// Source of the embedded `stream_io` module.
pub const STREAM_IO_SOURCE: &str = include_str!("../prelude/stream_io.coil");

/// The `io` names [`STREAM_IO_MODULE`] defines: a `use io::x` of one is a
/// `use stream_io::x` ([`forward_thread_uses`]).
pub const STREAM_IO_TRAITS: &[&str] = &["Read", "Write", "Close"];

/// Point each top-level `use thread::x` of a [`THREAD_LOCKS_FNS`] name at
/// [`THREAD_LOCKS_MODULE`], and each `use io::x` of a [`STREAM_IO_TRAITS`]
/// name at [`STREAM_IO_MODULE`], where `x` is written in Coil.
pub fn forward_thread_uses(ast: &mut parser::ast::Output<'_>) {
    use parser::ast::Expression;
    fn visit(e: &mut Expression<'_>) {
        match e {
            Expression::Use { path, name, .. } => {
                if path.len() == 1 && path[0] == "thread" && THREAD_LOCKS_FNS.contains(&name.as_str()) {
                    path[0] = THREAD_LOCKS_MODULE.to_string();
                }
                if path.len() == 1 && path[0] == "io" && STREAM_IO_TRAITS.contains(&name.as_str()) {
                    path[0] = STREAM_IO_MODULE.to_string();
                }
                if path.len() == 2 && path[0] == "ffi" && path[1] == "types" && FFI_BUFFERS_TYPES.contains(&name.as_str()) {
                    *path = vec![FFI_BUFFERS_MODULE.to_string()];
                }
            }
            Expression::Fragment(items) => items.iter_mut().for_each(|i| visit(&mut i.1)),
            _ => {}
        }
    }
    if let Expression::Program(children) = ast.1.as_mut() {
        children.iter_mut().for_each(|c| visit(&mut c.1));
    }
}

/// An enum the core prelude marks with `#[lang(..)]`.
#[derive(Debug)]
pub struct LangEnum {
    /// The lang item (`option`, `result`).
    pub lang: String,
    pub name: String,
    pub type_params: Vec<String>,
    /// Variants in tag order, each with its payload's type parameter names.
    pub variants: Vec<(String, Vec<String>)>,
}

/// The `#[lang]` enums of [`CORE_SOURCE`], parsed once. The checker builds
/// `Option` and `Result` from these declarations.
pub fn core_lang_enums() -> &'static [LangEnum] {
    use parser::ast::EnumVariantPayload;
    use parser::ast::Expression;
    static ENUMS: std::sync::OnceLock<Vec<LangEnum>> = std::sync::OnceLock::new();
    ENUMS.get_or_init(|| {
        let ast = parser::Pratt::default()
            .parse(CORE_SOURCE)
            .expect("core prelude parses");
        let Expression::Program(items) = ast.1.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in items {
            let Expression::EnumDecl { attrs, name, type_params, variants, .. } = item.1.as_ref()
            else {
                continue;
            };
            let Some(lang) = crate::attrs::lang_item(attrs) else { continue };
            let variants = variants
                .iter()
                .filter_map(|v| match v.1.as_ref() {
                    Expression::EnumVariant { name, payload, .. } => {
                        let params = match payload {
                            EnumVariantPayload::Unit => Vec::new(),
                            EnumVariantPayload::Tuple(parts) => parts
                                .iter()
                                .map(|p| match p.1.as_ref() {
                                    Expression::Type(t) | Expression::Identifier(t) => t.to_string(),
                                    _ => panic!("core prelude: `{name}` payloads must be type parameters"),
                                })
                                .collect(),
                            EnumVariantPayload::Record(_) => {
                                panic!("core prelude: `{name}` must be a tuple variant")
                            }
                        };
                        Some((name.to_string(), params))
                    }
                    _ => None,
                })
                .collect();
            out.push(LangEnum {
                lang: lang.to_string(),
                name: name.to_string(),
                type_params: type_params.iter().map(|p| p.name.to_string()).collect(),
                variants,
            });
        }
        out
    })
}

/// Derives [`DERIVE_MODULE`] declares: usable without a `use`.
pub const PRELUDE_DERIVES: &[&str] = &[
    "Show",
    "Eq",
    "Ord",
    "Default",
    "Hash",
    "Send",
    "Sensitive",
];

/// Pseudo path the embedded `macro` module is compiled from.
pub fn macro_module_path() -> PathBuf {
    PathBuf::from("<coil>/macro.coil")
}

/// Pseudo path of the built-in derive module.
pub fn derive_module_path() -> PathBuf {
    PathBuf::from("<coil>/derive.coil")
}

/// Pseudo path of the embedded task module.
pub fn task_module_path() -> PathBuf {
    PathBuf::from("<coil>/task.coil")
}

/// Pseudo path of the embedded `process` module.
pub fn process_module_path() -> PathBuf {
    PathBuf::from("<coil>/process.coil")
}

pub fn simd_module_path() -> PathBuf {
    PathBuf::from("<coil>/simd.coil")
}

/// Pseudo path of the embedded `signal` module.
pub fn signal_module_path() -> PathBuf {
    PathBuf::from("<coil>/signal.coil")
}

/// Pseudo path of the embedded `arbitrary` module.
pub fn arbitrary_module_path() -> PathBuf {
    PathBuf::from("<coil>/arbitrary.coil")
}

/// Pseudo path of the embedded `thread_locks` module.
pub fn thread_locks_module_path() -> PathBuf {
    PathBuf::from("<coil>/thread_locks.coil")
}

/// Pseudo path of the embedded `ffi_buffers` module.
pub fn ffi_buffers_module_path() -> PathBuf {
    PathBuf::from("<coil>/ffi_buffers.coil")
}

/// Pseudo path of the embedded `stream_io` module.
pub fn stream_io_module_path() -> PathBuf {
    PathBuf::from("<coil>/stream_io.coil")
}

/// Pseudo path of the embedded `FORMAT` renderer module.
pub fn fmt_render_module_path() -> PathBuf {
    PathBuf::from("<coil>/string/formatting.coil")
}

/// Pseudo path of the core prelude module.
pub fn core_module_path() -> PathBuf {
    PathBuf::from("<coil>/core.coil")
}

/// Embedded source for a pseudo path.
pub fn embedded_source(path: &Path) -> Option<&'static str> {
    if path == macro_module_path() {
        Some(MACRO_SOURCE)
    } else if path == derive_module_path() {
        Some(DERIVE_SOURCE)
    } else if path == task_module_path() {
        Some(TASK_SOURCE)
    } else if path == process_module_path() {
        Some(PROCESS_SOURCE)
    } else if path == simd_module_path() {
        Some(SIMD_SOURCE)
    } else if path == signal_module_path() {
        Some(SIGNAL_SOURCE)
    } else if path == arbitrary_module_path() {
        Some(ARBITRARY_SOURCE)
    } else if path == core_module_path() {
        Some(CORE_SOURCE)
    } else if path == thread_locks_module_path() {
        Some(THREAD_LOCKS_SOURCE)
    } else if path == stream_io_module_path() {
        Some(STREAM_IO_SOURCE)
    } else if path == ffi_buffers_module_path() {
        Some(FFI_BUFFERS_SOURCE)
    } else if path == mem_module_path() {
        Some(include_str!("../prelude/mem.coil"))
    } else if path == mem_rc_module_path() {
        Some(mem_rc_source())
    } else if path == mem_arena_module_path() {
        Some(mem_arena_source())
    } else if path == mem_gc_module_path() {
        Some(mem_gc_source())
    } else if path == mem_region_module_path() {
        Some(mem_region_source())
    } else if path == mem_slab_module_path() {
        Some(mem_slab_source())
    } else if path == rt_module_path() {
        Some(rt_source())
    } else if path == fmt_render_module_path() {
        Some(FMT_RENDER_SOURCE)
    } else {
        None
    }
}

/// The modules the compiler embeds (`compiler/src/prelude/*.coil`).
pub const EMBEDDED_MODULES: [&str; 19] = [
    MEM_MODULE,
    MACRO_MODULE,
    DERIVE_MODULE,
    TASK_MODULE,
    PROCESS_MODULE,
    SIMD_MODULE,
    SIGNAL_MODULE,
    ARBITRARY_MODULE,
    CORE_MODULE,
    THREAD_LOCKS_MODULE,
    STREAM_IO_MODULE,
    FFI_BUFFERS_MODULE,
    MEM_RC_MODULE,
    MEM_ARENA_MODULE,
    MEM_GC_MODULE,
    MEM_REGION_MODULE,
    MEM_SLAB_MODULE,
    FMT_RENDER_MODULE,
    RT_MODULE,
];

/// Module path of an embedded pseudo path.
pub fn embedded_module(path: &Path) -> Option<&'static str> {
    if path == macro_module_path() {
        Some(MACRO_MODULE)
    } else if path == derive_module_path() {
        Some(DERIVE_MODULE)
    } else if path == task_module_path() {
        Some(TASK_MODULE)
    } else if path == process_module_path() {
        Some(PROCESS_MODULE)
    } else if path == simd_module_path() {
        Some(SIMD_MODULE)
    } else if path == signal_module_path() {
        Some(SIGNAL_MODULE)
    } else if path == arbitrary_module_path() {
        Some(ARBITRARY_MODULE)
    } else if path == core_module_path() {
        Some(CORE_MODULE)
    } else if path == thread_locks_module_path() {
        Some(THREAD_LOCKS_MODULE)
    } else if path == stream_io_module_path() {
        Some(STREAM_IO_MODULE)
    } else if path == ffi_buffers_module_path() {
        Some(FFI_BUFFERS_MODULE)
    } else if path == mem_module_path() {
        Some(MEM_MODULE)
    } else if path == mem_rc_module_path() {
        Some(MEM_RC_MODULE)
    } else if path == mem_arena_module_path() {
        Some(MEM_ARENA_MODULE)
    } else if path == mem_gc_module_path() {
        Some(MEM_GC_MODULE)
    } else if path == mem_region_module_path() {
        Some(MEM_REGION_MODULE)
    } else if path == mem_slab_module_path() {
        Some(MEM_SLAB_MODULE)
    } else if path == rt_module_path() {
        Some(RT_MODULE)
    } else if path == fmt_render_module_path() {
        Some(FMT_RENDER_MODULE)
    } else {
        None
    }
}

/// Embedded module a `use path::name` refers to, if any.
pub fn embedded_use(path: &[String], name: &str) -> Option<(PathBuf, &'static str)> {
    let head = path.first().map(String::as_str).unwrap_or(name);
    if head == MACRO_MODULE {
        return Some((macro_module_path(), MACRO_MODULE));
    }
    if head == TASK_MODULE {
        return Some((task_module_path(), TASK_MODULE));
    }
    if head == PROCESS_MODULE {
        return Some((process_module_path(), PROCESS_MODULE));
    }
    if head == SIMD_MODULE {
        return Some((simd_module_path(), SIMD_MODULE));
    }
    if head == SIGNAL_MODULE {
        return Some((signal_module_path(), SIGNAL_MODULE));
    }
    if head == ARBITRARY_MODULE {
        return Some((arbitrary_module_path(), ARBITRARY_MODULE));
    }
    if head == THREAD_LOCKS_MODULE {
        return Some((thread_locks_module_path(), THREAD_LOCKS_MODULE));
    }
    if head == STREAM_IO_MODULE {
        return Some((stream_io_module_path(), STREAM_IO_MODULE));
    }
    if head == FFI_BUFFERS_MODULE {
        return Some((ffi_buffers_module_path(), FFI_BUFFERS_MODULE));
    }
    if matches!(path, [parent, child] if parent == MEM_MODULE && child == "slab")
        || matches!(path, [parent] if parent == MEM_MODULE && name == "slab")
    {
        return Some((mem_slab_module_path(), MEM_SLAB_MODULE));
    }
    if head == MEM_MODULE && path.len() <= 1 {
        return Some((mem_module_path(), MEM_MODULE));
    }
    if head == MEM_RC_MODULE {
        return Some((mem_rc_module_path(), MEM_RC_MODULE));
    }
    if head == MEM_ARENA_MODULE {
        return Some((mem_arena_module_path(), MEM_ARENA_MODULE));
    }
    if head == MEM_GC_MODULE {
        return Some((mem_gc_module_path(), MEM_GC_MODULE));
    }
    if head == MEM_REGION_MODULE {
        return Some((mem_region_module_path(), MEM_REGION_MODULE));
    }
    (head == DERIVE_MODULE).then(|| (derive_module_path(), DERIVE_MODULE))
}

/// Function a `derive Name` is lowered to.
pub fn derive_fn_name(name: &str) -> String {
    format!("__derive_{name}")
}

/// Function a macro `attr name` is lowered to.
pub fn attr_fn_name(name: &str) -> String {
    format!("__attr_{name}")
}

/// Function a `macro name` is lowered to.
pub fn macro_fn_name(name: &str) -> String {
    format!("__macro_{name}")
}

/// Function the `k`-th overload of `macro name` is lowered to: the first
/// keeps [`macro_fn_name`], later ones get a suffix.
pub fn macro_overload_fn_name(name: &str, k: usize) -> String {
    match k {
        0 => macro_fn_name(name),
        k => format!("__macro_{name}__{k}"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacroKind {
    Derive,
    Attr,
    /// `macro name(…)`, used as `name!(…)`.
    Function,
    /// A top-level `comptime { … }` block: its own expansion program.
    Comptime,
}

impl MacroKind {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Derive => "derive",
            Self::Attr => "attribute macro",
            Self::Function => "macro",
            Self::Comptime => "`comptime` block",
        }
    }
}

/// What a macro receives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacroInput {
    TypeDecl,
    FnDecl,
    /// A function-style macro's arguments: `Expr` parameters, the last one
    /// possibly `Vec<Expr>` (the rest).
    Exprs,
}

/// Where a function-style macro call sits, which decides how its output
/// parses and where it goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallPosition {
    /// A derive or attribute on a declaration.
    Decl,
    /// `name!(…);` at the top level: the output is items.
    Item,
    /// `name!(…);` in a block: the output is statements.
    Stmt,
    /// Anywhere else: the output is one expression.
    Expr,
}

/// A `derive` or macro `attr` declared by a module.
#[derive(Clone, Debug)]
pub struct MacroDecl {
    pub kind: MacroKind,
    /// Name as used at the call site (`ToJson`, `log`).
    pub name: String,
    /// Lowered function name ([`derive_fn_name`] / [`attr_fn_name`]).
    pub fn_name: String,
    /// Field / variant attributes a derive owns (`attrs(json)`).
    pub helpers: Vec<String>,
    pub input: MacroInput,
    /// Extra parameters of an attribute macro, or every parameter of a
    /// function-style macro: `(name, type as written)`.
    pub params: Vec<(String, String)>,
}

impl MacroDecl {
    /// A function-style macro's arity: the fixed `Expr` parameters, and
    /// whether a last `Vec<Expr>` takes the rest.
    pub fn arity(&self) -> (usize, bool) {
        let rest = self.params.last().is_some_and(|(_, t)| t.starts_with("Vec<"));
        (self.params.len() - usize::from(rest), rest)
    }

    /// Whether a call with `argc` arguments fits this macro's arity.
    pub fn accepts(&self, argc: usize) -> bool {
        match self.arity() {
            (fixed, true) => argc >= fixed,
            (fixed, false) => argc == fixed,
        }
    }

    /// The arity as an error message words it: `2`, `at least 1`.
    pub fn describe_arity(&self) -> String {
        match self.arity() {
            (fixed, true) => format!("at least {fixed}"),
            (fixed, false) => fixed.to_string(),
        }
    }
}

/// An attribute argument as written: `key = value`, or positional (`key` empty).
#[derive(Clone, Debug, PartialEq)]
pub struct MacroArg {
    pub key: String,
    /// Literal value; strings without their quotes.
    pub value: String,
    /// `string`, `int`, `float`, `bool` or `ident`.
    pub kind: &'static str,
}

/// A use of a user macro found during attribute expansion.
#[derive(Clone, Debug)]
pub struct PendingMacro {
    pub kind: MacroKind,
    pub name: String,
    /// Span of the declaration it applies to, or of the `name!(…)` call
    /// (identifies it in the AST).
    pub target: parser::SimpleSpan,
    pub position: CallPosition,
    /// Owning class for an `impl` method, `None` for a top-level item.
    pub owner: Option<String>,
    /// Attribute arguments (attribute macros).
    pub args: Vec<MacroArg>,
    /// Where diagnostics point: the declaration header or the call.
    pub range: Range<usize>,
    /// Field / variant attributes on the type (derives): each must be a
    /// helper of one of the type's derives.
    pub member_attrs: Vec<String>,
    /// For a use in macro output: the module that produced it, whose own
    /// macros resolve without an import where the output lands.
    pub from_provider: Option<PathBuf>,
}

/// A compiled expansion program: everything a host needs to run its entries.
/// It depends only on the providing modules, so one is compiled per provider
/// set and reused for every macro call (see `pipeline_macros`).
pub struct CompiledExpansion {
    pub constants: std::sync::Arc<Vec<u64>>,
    pub strings: std::sync::Arc<Vec<String>>,
    pub static_slot_count: u32,
    pub program_debug: common::ProgramDebug,
    /// Per-class field word kinds, so captured instances know which fields
    /// are scalars.
    pub class_word_kinds: Vec<common::ClassWordKinds>,
    /// Word kind of each static slot (`common::WORD_*`).
    pub static_word_kinds: std::sync::Arc<Vec<u8>>,
    /// The program's bodies for a host that runs MIR
    /// ([`MacroHost::runs_mir`]), else empty.
    pub mir: std::sync::Arc<Vec<crate::mir::NativeBody>>,
    /// What the host made of [`Self::mir`], made once for every thread that
    /// runs the program.
    pub runnable: std::sync::OnceLock<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

/// Runs a compiled expansion program. Implemented by the `comptime` crate on
/// top of the runtime so the compiler itself does not depend on `machine`.
pub trait MacroHost: Send + Sync {
    /// Id of the compiler and runtime this host was built with, which keys the
    /// on-disk cache of compiled expansion programs; empty keeps none.
    fn build_id(&self) -> &'static str {
        ""
    }

    /// The host runs a program's MIR: compiles keep it for
    /// [`CompiledExpansion::mir`].
    fn runs_mir(&self) -> bool {
        false
    }

    /// Call each `(entry, input)`: `entry` is the offset of a
    /// `fn(string input) -> string`, each call within `limits` and with the
    /// IO `io` grants. Returns each result, or the panic / error text, with
    /// the IO the call did.
    fn run(
        &self,
        program: &CompiledExpansion,
        calls: &[(u32, String)],
        limits: &crate::ComptimeLimits,
        io: &ComptimeIo,
    ) -> Vec<MacroRun>;

    /// Compute `consts` in order on a compile-time run of `program`: call
    /// each initializer, store its value to its static slot (later
    /// initializers may read earlier ones), then capture every value as one
    /// snapshot, so values shared between them stay shared. An explicit
    /// item runs within `limits`; a silent one within the silent tier
    /// ([`crate::ComptimeLimits::SILENT_CALL_STEPS`] each,
    /// [`crate::ComptimeLimits::SILENT_MODULE_STEPS`] for all of them) and,
    /// when it fails, is left out instead of failing the rest.
    ///
    /// Then, on the same runtime (so a call can read the consts), each of
    /// `folds` runs within the silent tier; one that fails is `None`.
    ///
    /// An explicit item may do the IO `io[item.io]` grants; nothing else
    /// may do any.
    fn eval_consts(
        &self,
        program: &CompiledExpansion,
        consts: &[ConstEval],
        folds: &[FoldCall],
        limits: &crate::ComptimeLimits,
        io: &[ComptimeIo],
    ) -> Result<ConstEvalOutcome, ConstEvalError>;
}

/// A word or a string: an argument or result of a call folded at compile
/// time.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FoldValue {
    Word(u64),
    Text(String),
}

/// A pure call with constant arguments to compute at compile time: its
/// callee's entry, the arguments, and whether it returns a `string`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FoldCall {
    pub entry: u32,
    pub args: Vec<FoldValue>,
    pub text: bool,
}

/// A value to compute at compile time: the entry of its initializer
/// (`__static_init$NAME`), the static slot its value is stored to and that
/// slot's word kind (`common::WORD_*`). `silent` for a `static let`, whose
/// failure keeps its startup initializer; a `const`'s fails the build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstEval {
    pub entry: u32,
    pub slot: u32,
    pub kind: u8,
    pub silent: bool,
    /// A value with no snapshot form (a function value, a handle) keeps
    /// its startup initializer instead of failing the build: a `const`'s,
    /// not a `comptime` expression's.
    pub startup_ok: bool,
    /// Index of its grants in the request's `io` (unused when `silent`:
    /// silent work never does IO).
    pub io: u32,
    /// Its value from the result cache (its static slot already set):
    /// restored instead of calling the initializer.
    pub cached: Option<std::sync::Arc<common::HeapSnapshot>>,
    /// Record the IO it does, and when it did some, snapshot its value
    /// alone, for the result cache ([`ConstEvalOutcome::records`]).
    pub record: bool,
}

/// A `record` item that did IO: its index, the IO, and its value alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstRecord {
    pub index: usize,
    pub accesses: Vec<ComptimeAccess>,
    pub snapshot: common::HeapSnapshot,
}

/// The computed values, the silent items left out (indices into the
/// request), which keep their startup initializers, and each fold's
/// result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConstEvalOutcome {
    pub snapshot: common::HeapSnapshot,
    pub skipped: Vec<usize>,
    pub folded: Vec<Option<FoldValue>>,
    /// The folds that ran out of the silent tier's steps, with the
    /// microseconds each ran before it stopped: `comptime` would compute
    /// them (coil-lang#1918).
    pub over_budget: Vec<(usize, u64)>,
    pub records: Vec<ConstRecord>,
}

/// Why [`MacroHost::eval_consts`] gave no snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConstEvalError {
    /// Initializer `index` panicked or ran out of budget; the reason.
    Failed { index: usize, reason: String },
    /// A value reached from a const has no compile-time form. `root` is
    /// the index of the const in the request.
    Unsnapshottable(common::SnapshotError),
}

static DEFAULT_HOST: std::sync::OnceLock<std::sync::Arc<dyn MacroHost>> = std::sync::OnceLock::new();

/// Install the host new pipelines use to run macros (binaries call this once
/// at startup; see the `comptime` crate). Later calls are ignored.
pub fn install_default_host(host: std::sync::Arc<dyn MacroHost>) {
    let _ = DEFAULT_HOST.set(host);
}

/// The host installed with [`install_default_host`], if any.
pub fn default_host() -> Option<std::sync::Arc<dyn MacroHost>> {
    DEFAULT_HOST.get().cloned()
}

/// The IO one compile-time evaluation may do, resolved for the module its
/// code is in ([`crate::ComptimeGrants::for_module`]): files under `read` /
/// `write` (absolute), environment variables `env`, TCP connections to `net`
/// (`host` or `host:port`). The host checks each native call against it. `offline`
/// (`--comptime-offline`) refuses the environment and the network: an
/// evaluation runs then only when no cached result was found. `replay` is
/// the language server's offline mode: it also refuses writes, and its
/// refusals say to build the project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ComptimeIo {
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    pub env: Vec<String>,
    pub net: Vec<String>,
    pub offline: bool,
    pub replay: bool,
}

/// One granted IO call of a compile-time evaluation, as the result cache
/// records it ([`crate::comptime_cache`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ComptimeAccess {
    /// A file or directory read (absolute), with [`crate::comptime_cache::path_digest`]
    /// of it when first read.
    Read { path: PathBuf, digest: [u8; 32] },
    Write(PathBuf),
    Env(String),
    /// A TCP connection, `host:port`.
    Net(String),
}

/// One macro call's output (or failure) and the IO it did.
pub type MacroRun = (Result<String, String>, Vec<ComptimeAccess>);

impl ComptimeIo {
    /// The effect bits (`common::EffectFlags`) code with these grants may
    /// have while compiling.
    pub fn effects(&self) -> u16 {
        use common::EffectFlags as F;
        [
            (!self.read.is_empty(), F::READ),
            (!self.write.is_empty(), F::WRITE),
            (!self.env.is_empty(), F::ENV),
            (!self.net.is_empty(), F::NET),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .fold(0, |acc, (_, bits)| acc | bits)
    }

    pub fn check_read(&self, path: &str) -> Result<(), String> {
        if under_any(&absolute_path(Path::new(path)), &self.read) {
            return Ok(());
        }
        Err(format!("reading `{path}` while compiling needs `--comptime-read {}`", grant_hint(path)))
    }

    pub fn check_write(&self, path: &str) -> Result<(), String> {
        if under_any(&absolute_path(Path::new(path)), &self.write) {
            if self.replay {
                return Err(format!(
                    "the editor does not run compile-time code that writes files (`{path}`); build the project to run it"
                ));
            }
            return Ok(());
        }
        Err(format!("writing `{path}` while compiling needs `--comptime-write {}`", grant_hint(path)))
    }

    pub fn check_env(&self, name: &str) -> Result<(), String> {
        if self.env.iter().any(|n| n == name) {
            return self.check_online(&format!("reads environment variable `{name}`"));
        }
        Err(format!("reading environment variable `{name}` while compiling needs `--comptime-env {name}`"))
    }

    /// A TCP connection to `host:port`: granted by `host` or `host:port`.
    pub fn check_net(&self, host: &str, port: i64) -> Result<(), String> {
        let at = format!("{host}:{port}");
        if self.net.iter().any(|g| g.eq_ignore_ascii_case(host) || g.eq_ignore_ascii_case(&at)) {
            return self.check_online(&format!("connects to `{at}`"));
        }
        Err(format!("connecting to `{at}` while compiling needs `--comptime-net {at}`"))
    }

    fn check_online(&self, what: &str) -> Result<(), String> {
        if !self.offline {
            return Ok(());
        }
        if self.replay {
            return Err(format!(
                "the editor uses cached compile-time results only, and this one is not cached or is out of date: it {what} while compiling; build the project to record it"
            ));
        }
        Err(format!(
            "with `--comptime-offline` there is no cached result for this, and it {what} while compiling; build once without `--comptime-offline` to record it"
        ))
    }
}

/// The directory to grant for `path`: itself when it is one, else its
/// parent (`.` for a bare file name).
fn grant_hint(path: &str) -> String {
    let p = Path::new(path);
    if p.is_dir() {
        return path.to_string();
    }
    match p.parent().map(|d| d.to_string_lossy().into_owned()) {
        Some(d) if !d.is_empty() => format!("{d}/"),
        _ => ".".to_string(),
    }
}

fn under_any(path: &Path, roots: &[PathBuf]) -> bool {
    // A `..` left in a path that does not exist yet could climb out through
    // a symlink, so such a path is under nothing.
    !path.components().any(|c| c == std::path::Component::ParentDir) && roots.iter().any(|root| path.starts_with(root))
}

/// `path` made absolute against the working directory, with symlinks
/// resolved as far as it exists, so a link cannot lead out of a granted
/// directory. A part that does not exist yet is kept as written.
pub fn absolute_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    if let Ok(real) = joined.canonicalize() {
        return real;
    }
    // The longest prefix that exists, resolved, then the rest.
    let mut rest = Vec::new();
    let mut base = joined.as_path();
    loop {
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                base = parent;
                if let Ok(mut real) = base.canonicalize() {
                    real.extend(rest.iter().rev());
                    return real;
                }
            }
            // Ends in `..` or reached the root: leave it as written.
            _ => return joined,
        }
    }
}

/// Host natives a macro may call: pure computation only (no IO, files,
/// network, environment, clocks, threads or process control).
/// `mem_region_enter` / `mem_region_exit` open and close a region of the
/// isolate's own heap: the compiler puts them around a statement by itself
/// (automatic regions, `docs/internals/auto-regions.md`), in code a const
/// may call (#3646).
pub fn native_allowed_at_compile_time(name: &str) -> bool {
    matches!(
        name,
        "from_bytes" | "from_bytes_take" | "to_bytes" | "ord" | "char" | "hash_string" | "hash_combine" | "result_unit_probe" | "simd_axpy_reduce" | "black_box"
            | "mem_region_enter" | "mem_region_exit"
    ) || ["math_", "vec_", "packed_", "gc_", "string_"]
        .iter()
        .any(|p| name.starts_with(p))
}

/// Escape `s` as the body of a coil string literal.
pub fn escape_string_lit(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

/// `"…"` coil string literal for `s`.
pub fn string_lit(s: &str) -> String {
    format!("\"{}\"", escape_string_lit(s))
}

/// Drop what only the compile-time expansion program needs from a provider
/// module compiled into a program: the lowered macro functions in `decls`,
/// and its `use macro::…` items once nothing left in the module names what
/// they import. The program never calls a macro, and compiling the `macro`
/// module into it would clash with user types of the same names (`Code`,
/// `Reader`).
pub fn strip_compile_time_items(ast: &mut parser::ast::Output<'_>, source: &str, decls: &[MacroDecl]) {
    use parser::ast::Expression;
    let Expression::Program(children) = ast.1.as_mut() else {
        return;
    };
    children.retain(|c| match c.1.as_ref() {
        Expression::Function { name, .. } => !decls.iter().any(|d| d.fn_name == *name),
        _ => true,
    });
    fn macro_use(node: &parser::ast::Output<'_>) -> bool {
        matches!(node.1.as_ref(), Expression::Use { path, .. } if path.first().map(String::as_str) == Some(MACRO_MODULE))
    }
    fn imported(node: &parser::ast::Output<'_>, out: &mut Vec<String>) {
        match node.1.as_ref() {
            Expression::Use { name, alias, .. } if macro_use(node) => {
                out.push(alias.clone().unwrap_or_else(|| name.clone()));
            }
            Expression::Fragment(items) => items.iter().for_each(|i| imported(i, out)),
            _ => {}
        }
    }
    let mut names = Vec::new();
    children.iter().for_each(|c| imported(c, &mut names));
    if names.is_empty() || names.iter().any(|n| n == "*") {
        return;
    }
    let mentions = |text: &str, name: &str| {
        text.match_indices(name).any(|(at, _)| {
            let before = text[..at].chars().next_back();
            let after = text[at + name.len()..].chars().next();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
    };
    let still_used = children.iter().any(|c| {
        let is_use = matches!(c.1.as_ref(), Expression::Use { .. } | Expression::Fragment(_));
        !is_use
            && source
                .get(c.0.into_range())
                .is_some_and(|text| names.iter().any(|n| mentions(text, n)))
    });
    if still_used {
        return;
    }
    fn drop_macro_uses(items: &mut Vec<parser::ast::Output<'_>>) {
        items.retain(|i| !macro_use(i));
        for i in items.iter_mut() {
            if let Expression::Fragment(inner) = i.1.as_mut() {
                drop_macro_uses(inner);
            }
        }
    }
    drop_macro_uses(children);
}

#[cfg(test)]
mod mem_rc_tests {
    #[test]
    fn slab_is_an_exact_child_of_mem() {
        use super::*;
        let slab = Some((mem_slab_module_path(), MEM_SLAB_MODULE));
        assert_eq!(embedded_use(&["mem".into()], "slab"), slab);
        assert_eq!(embedded_use(&["mem".into(), "slab".into()], "refill"), slab);
        assert_eq!(embedded_use(&["mem".into()], "Strategy"), Some((mem_module_path(), MEM_MODULE)));
        assert_eq!(embedded_use(&["mem".into(), "raw".into()], "load64"), None);
        assert_eq!(embedded_use(&["mem".into(), "slab".into(), "other".into()], "x"), None);
        assert_eq!(embedded_use(&["mem_slab".into()], "refill"), None);
    }

    /// Every layout mark of the counting hooks' source is written in.
    #[test]
    fn hooks_carry_the_layout() {
        for src in [super::mem_rc_source(), super::mem_arena_source(), super::mem_gc_source()] {
            assert!(!src.contains("LAYOUT_"), "a layout name is left in a hooks module:\n{src}");
            assert!(src.contains("fn retain(int s)") && src.contains("fn release(int s)") && src.contains("fn alloc(int class"));
        }
        let region = super::mem_region_source();
        assert!(!region.contains("LAYOUT_") && region.contains("fn alloc(int class"));
        let slab = super::mem_slab_source();
        assert!(!slab.contains("LAYOUT_") && slab.contains("fn refill(int class, int slot)"));
    }
}

//! A package on the runtime written in Coil, for `coil package --target
//! wasm32-wasip1 --runtime coil` (`docs/internals/wasm.md`, "On the runtime
//! written in Coil"): one standalone module with no Rust code in it.
//!
//! The program's bodies lower as they do for a running runtime
//! ([`crate::emit`]), with the context and object offsets of the packaging
//! host, which are the ones `compiler/src/prelude/rt.coil` reads on every
//! target. Each `coil_native_*` helper they call is a thunk to the runtime's
//! body for it (`common::RUNTIME_ENTRIES`, else a `wasm_*` body of rt.coil's
//! wasi block). The runtime's bodies lower here: they are plain functions
//! of whole words (`#[no_alloc]`), as native code compiles them in place
//! (`coil-native`'s `emit_hook_body`). What they call in C is a `wasi_*`
//! body of rt.coil's wasi block over the WASI imports (`coil_wasi_*`), or
//! an operation this module does in place (`coil_wasm_*`, `coil_rt_*`).
//!
//! Anything that is not there stops the package with the list of what is
//! missing: nothing falls back to the interpreter, which the module does
//! not have.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use compiler::native_mir::{BlockId, Label, MirBinOp, MirCmpOp, MirConst, MirFunc, MirInst, MirTy, MirUnaryOp, NativeBody, Terminator, ValueId};
use common::rt_layout::{self, NativeSite};

use crate::cfg::{self, Cfg};
use crate::enc::{self, Code, uleb};
use crate::hooks;
use crate::roots::{self, Slots};
use crate::ccall;
use crate::externs::{self, Call};
use crate::module::{Absorb, Linked};
use crate::{FuncType, emit, exports, lower_all};

/// The bytes of the host's stack the program's frames and those of the
/// runtime's bodies between them may take, as each is estimated: a call
/// past it panics. Below wasmtime's default 512 KiB.
const STACK_BUDGET: i32 = 384 * 1024;

/// The stacks of a module.
#[derive(Clone, Copy)]
pub struct Stack {
    /// The bytes of the host's stack its calls may take ([`STACK_BUDGET`]).
    pub budget: i32,
    /// Where the shadow stack's top is, a multiple of 64 KiB: it grows down
    /// from here, and the data starts here.
    pub top: u32,
}

impl Default for Stack {
    fn default() -> Self {
        Self { budget: STACK_BUDGET, top: 1 << 20 }
    }
}

/// The bytes of the WASI state block (`coil_wasm_state()`, rt.coil's
/// `WS_*`); its first word is where the C allocator's memory starts.
const STATE_BYTES: usize = 4096;

/// Where that memory ends (`WS_END`).
const STATE_END: u32 = 408;

/// Whether the data was copied to its place (threads), in the state of the
/// module's first thread.
const DATA_IN: u32 = 504;

/// The largest block the runtime's `mmap` gives, in the state (`WS_MOST`).
pub const STATE_MOST: u32 = 896;

/// A thread's block (rt.coil's `WS_THREAD`).
const THREAD_BLOCK: i32 = 1048560;

/// What [`build`] takes.
pub struct Input<'a> {
    /// The program's bodies, with its native start.
    pub program: &'a [NativeBody],
    /// Their entry ids.
    pub pcs: &'a HashMap<String, u32>,
    /// The start's name (`common::NATIVE_START_NAME`). `None` in a module
    /// whose host calls its bodies itself ([`Output::inside`]).
    pub start: Option<&'a str>,
    /// Static slots there are besides those the program names.
    pub static_slots: usize,
    /// The runtime's bodies, compiled for this target.
    pub runtime: &'a [NativeBody],
    pub strings: &'a [String],
    pub constants: &'a [u64],
    pub class_kinds: &'a [common::ClassWordKinds],
    pub options: common::MemoryOptions,
    pub debug: &'a common::ProgramDebug,
    pub custom_strategy: bool,
    /// The program's memory strategy.
    pub memory: common::MemoryStrategy,
    /// Whether a type of the program can close a cycle
    /// (`coil_runtime::may_cycle`): the module then carries the collector.
    pub cycles: bool,
    /// The program's `extern fn`s, exported by their C names (#3516).
    pub exports: &'a [common::ExportedFn],
    /// Its `extern struct`s, laid out for wasm32.
    pub structs: &'a [common::CStructLayout],
    /// The C the program links, if any.
    pub c: Option<C<'a>>,
    /// Threads: instances of the module on a memory they share (WASI's
    /// `thread-spawn`, or Emscripten's pthreads).
    pub threads: bool,
    /// Its stacks, but for a module with C libraries or threads, which has
    /// the default ones.
    pub stack: Stack,
}

/// What the module of a program's C exports besides the C functions the
/// program calls: what the runtime is added to it with, and the C library's
/// wrappers of the WASI functions the runtime calls, which import them.
pub fn c_exports() -> Vec<String> {
    let own = ["__stack_pointer", "__wasm_call_ctors", "malloc", "realloc", "free", "exit"];
    own.into_iter().map(str::to_string).chain(WASI.iter().map(|w| format!("__wasi_{}", w.0))).collect()
}

/// The C libraries of a program, linked with the C library
/// (`package_wasm::link_c`): the module the program is added to.
pub struct C<'a> {
    pub module: &'a [u8],
    /// Whether it is Emscripten's (scripts/wasm/web_base.c): it has the WASI
    /// functions as `coil_wasi_*`, takes memory for the runtime with
    /// `coil_web_pages`, and JavaScript runs its constructors and `main`.
    pub web: bool,
    /// The C functions the program calls: each one's library and name.
    pub functions: &'a [(String, String)],
    /// Those it declares and never calls, which need not be in the module:
    /// the program looks its declarations up as it starts.
    pub uncalled: &'a [(String, String)],
}

/// What [`build`] made.
pub struct Output {
    pub module: Vec<u8>,
    /// Program bodies compiled, and runtime bodies the module carries.
    pub program: usize,
    pub runtime: usize,
    /// What a host needs that calls the program's bodies itself.
    pub inside: Option<Inside>,
    /// The WASI block's state ([`STATE_MOST`]).
    pub state: u32,
    /// What `coil test` needs that runs a case of the program.
    pub test: Test,
}

/// How a host picks a test case and reads its coverage: words of the
/// memory, as it is before `_start`.
#[derive(Default)]
pub struct Test {
    /// Where the program's start is written ([`Self::starts`]): `main`'s
    /// until the host writes another. 0 without cases.
    pub start: u32,
    /// What starts each case, by its number
    /// (`coil_runtime::case_starts`).
    pub starts: HashMap<usize, u32>,
    /// A 32-bit count of hits for each coverage probe of the program
    /// (`compiler::native_mir::coverage`), and how many there are.
    pub probes: u32,
    pub probes_len: usize,
}

/// Where things are in a module without a start.
pub struct Inside {
    /// The context, the program's statics, the runtime's state and the texts
    /// of a panic's report, which `coil_rt::finish` takes.
    pub ctx: u32,
    pub statics: u32,
    pub rt: u32,
    pub texts: u32,
    /// The WASI block's state ([`STATE_MOST`]).
    pub state: u32,
    /// The function that calls the body of each entry id: `(ctx, args)`
    /// to its result, with the arguments' words at `args`.
    pub entries: HashMap<u32, u32>,
    /// The function of each runtime body the module has: those of
    /// [`common::RUNTIME_INSIDE_BODIES`] always.
    pub runtime: HashMap<String, u32>,
    /// The functions of the program's own code.
    pub program: Vec<u32>,
    /// The one through which they call the host natives: `(ctx, native,
    /// layout, args, count)`.
    pub host: u32,
    /// The bodies with no code, and why: such a one calls [`REFUSED`] with
    /// its index here.
    pub refused: Vec<String>,
}

/// The host native a body without code calls ([`Inside::refused`]): no
/// native has this id.
pub const REFUSED: u16 = u16::MAX;

/// A body with `f`'s signature that says it is refused as `index`.
fn refused_body(f: &MirFunc, index: usize) -> MirFunc {
    use compiler::native_mir::MirBlock;
    let mut out = MirFunc::new(&f.name);
    out.params = f.params.clone();
    out.types = f.params.iter().map(|&p| f.types[p.0 as usize]).collect();
    for (i, p) in out.params.iter_mut().enumerate() {
        *p = ValueId(i as u32);
    }
    out.ret_ty = f.ret_ty;
    out.ret_hi_ty = f.ret_hi_ty;
    let mut b = MirBlock::new(BlockId(0));
    let mut word = |b: &mut MirBlock, c: MirConst, ty: MirTy| {
        out.types.push(ty);
        let dest = ValueId(out.types.len() as u32 - 1);
        b.insts.push(MirInst::Const { dest, c });
        dest
    };
    let index = word(&mut b, MirConst::I64(index as i64), MirTy::I64);
    let mut result = |ty: Option<MirTy>, b: &mut MirBlock| {
        ty.map(|ty| match ty {
            MirTy::F64 => word(b, MirConst::F64(0), ty),
            MirTy::Bool => word(b, MirConst::Bool(false), ty),
            _ => word(b, MirConst::I64(0), ty),
        })
    };
    let (lo, hi) = (result(f.ret_ty, &mut b), result(f.ret_hi_ty, &mut b));
    out.types.push(MirTy::I64);
    let dest = ValueId(out.types.len() as u32 - 1);
    b.insts.push(MirInst::HostInvoke { dest, dest_hi: None, native_id: REFUSED, layout: 0, args: vec![index] });
    b.term = Some(Terminator::Return { lo, hi, more: Vec::new() });
    out.blocks = vec![b];
    out
}

/// The WASI preview 1 functions the wasi block may import, as
/// `coil_wasi_<name>`: their parameter types and whether they return an
/// errno.
const WASI: &[(&str, &[u8], bool)] = {
    use enc::{I32 as P, I64 as W};
    &[
        ("args_get", &[P, P], true),
        ("args_sizes_get", &[P, P], true),
        ("environ_get", &[P, P], true),
        ("environ_sizes_get", &[P, P], true),
        ("clock_time_get", &[P, W, P], true),
        ("fd_close", &[P], true),
        ("fd_fdstat_get", &[P, P], true),
        ("fd_filestat_get", &[P, P], true),
        ("fd_prestat_get", &[P, P], true),
        ("fd_prestat_dir_name", &[P, P, P], true),
        ("fd_read", &[P, P, P, P], true),
        ("fd_readdir", &[P, P, P, W, P], true),
        ("fd_seek", &[P, W, P, P], true),
        ("fd_write", &[P, P, P, P], true),
        ("path_create_directory", &[P, P, P], true),
        ("path_filestat_get", &[P, P, P, P, P], true),
        ("path_open", &[P, P, P, P, P, W, W, P, P], true),
        ("path_readlink", &[P, P, P, P, P, P], true),
        ("path_remove_directory", &[P, P, P], true),
        ("path_rename", &[P, P, P, P, P, P], true),
        ("path_symlink", &[P, P, P, P, P], true),
        ("path_unlink_file", &[P, P, P], true),
        ("poll_oneoff", &[P, P, P, P], true),
        ("proc_exit", &[P], false),
        ("random_get", &[P, P], true),
        ("sched_yield", &[], true),
    ]
};

/// The prefix of the WASI imports rt.coil declares.
const WASI_PREFIX: &str = "coil_wasi_";

/// The helpers a program body may call: [`emit::HELPERS`] and the wide
/// lane operations.
fn helper_list() -> Vec<(&'static str, Vec<u8>, Vec<u8>)> {
    use enc::{I32 as P, I64 as W};
    let mut out: Vec<(&'static str, Vec<u8>, Vec<u8>)> = emit::HELPERS.iter().map(|&(n, p, r)| (n, p.to_vec(), r.to_vec())).collect();
    out.push(("coil_native_still", vec![P], vec![]));
    out.push(("coil_native_ffi", vec![P, W, W, P, W], vec![W]));
    out.push((emit::WIDE_PUSH, vec![P, W, P, W], vec![W]));
    out.push((emit::WIDE_INDEX, vec![P, W, W, W, P], vec![W]));
    out.push((emit::WIDE_STORE, vec![P, W, W, P, W], vec![W]));
    out
}

/// The body a helper's thunk calls: the runtime's entry, else the wasi
/// block's `wasm_<name>`.
fn helper_body(name: &str, runtime: &HashMap<&str, usize>) -> Option<String> {
    if let Some((_, body)) = common::runtime_entries().find(|(s, _)| *s == name)
        && runtime.contains_key(body)
    {
        return Some(body.to_string());
    }
    let own = format!("coil_rt::wasm_{}", name.strip_prefix("coil_native_").unwrap_or(name));
    runtime.contains_key(own.as_str()).then_some(own)
}

/// Lay out the data: each block's address, in one segment from `base`.
struct Data {
    base: u32,
    bytes: Vec<u8>,
}

impl Data {
    fn put(&mut self, align: u32, bytes: &[u8]) -> u32 {
        let at = (self.base + self.bytes.len() as u32).next_multiple_of(align);
        self.bytes.resize((at - self.base) as usize, 0);
        self.bytes.extend_from_slice(bytes);
        at
    }

    fn zeros(&mut self, align: u32, n: usize) -> u32 {
        self.put(align, &vec![0; n])
    }

    fn words(&mut self, words: &[u64]) -> u32 {
        self.put(8, &words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>())
    }

    fn word(&mut self, at: u32, v: u64) {
        let i = (at - self.base) as usize;
        self.bytes[i..i + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn end(&self) -> u32 {
        self.base + self.bytes.len() as u32
    }

    /// A NUL-terminated text.
    fn text(&mut self, s: &[u8]) -> u32 {
        let mut z = s.to_vec();
        z.push(0);
        self.put(1, &z)
    }

    /// A table of the addresses of `texts` as C strings (0: none).
    fn text_table<'t>(&mut self, texts: impl Iterator<Item = Option<&'t str>>) -> u32 {
        let addrs: Vec<u64> = texts.map(|t| t.map_or(0, |t| u64::from(self.text(t.as_bytes())))).collect();
        let bytes: Vec<u8> = addrs.iter().flat_map(|a| a.to_le_bytes()).collect();
        self.put(8, if bytes.is_empty() { &[0; 8] } else { &bytes })
    }
}

impl Data {
    /// Each stretch with something in it: the memory starts zeroed, so the
    /// runs of zeros between (the heap's state, the tables) take no bytes.
    fn runs(&self) -> Vec<(usize, usize)> {
        let bytes = &self.bytes;
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == 0 {
                i += 1;
                continue;
            }
            let start = i;
            let mut end = i;
            while i < bytes.len() && i - end < 32 {
                if bytes[i] != 0 {
                    end = i + 1;
                }
                i += 1;
            }
            runs.push((start, end));
        }
        runs
    }
}

/// The function types of the module, deduplicated.
struct Types {
    /// The index of the first (those before it are the C module's).
    base: u32,
    list: Vec<FuncType>,
}

impl Types {
    fn of(&mut self, params: Vec<u8>, results: Vec<u8>) -> u32 {
        let t = FuncType { params, results };
        let i = self.list.iter().position(|x| *x == t).unwrap_or_else(|| {
            self.list.push(t);
            self.list.len() - 1
        });
        self.base + i as u32
    }

    fn words(&mut self, n: usize) -> u32 {
        self.of(vec![enc::I64; n], vec![enc::I64])
    }
}

/// Build the module, or say what it lacks.
pub fn build(input: &Input) -> Result<Output, String> {
    let mut gaps: BTreeSet<String> = BTreeSet::new();
    let inside = input.start.is_none();
    // Each `defer` pad a body of its own, after the program's: the
    // runtime calls it through the table (`coil_rt::defer`).
    let mut all: Vec<NativeBody> = input.program.to_vec();
    let mut pad_of: Vec<(usize, usize)> = Vec::new();
    for (i, b) in input.program.iter().enumerate() {
        if let Some(pad) = &b.mir.cleanup {
            pad_of.push((i, all.len()));
            // Its homes are its function's, which its entry is given.
            let mut mir = (**pad).clone();
            mir.home_base = Some(mir.home_base.unwrap_or(0));
            all.push(NativeBody { name: format!("{} pad", b.name), entry: None, mir });
        }
    }
    // Every body needs an entry id here: there is no interpreter to name.
    let mut pcs = input.pcs.clone();
    let mut next_pc = pcs.values().copied().max().map_or(0, |m| m + 1);
    for b in &all {
        if !pcs.contains_key(&b.name) {
            pcs.insert(b.name.clone(), next_pc);
            next_pc += 1;
        }
    }
    // The strategy's own hooks are bodies of the runtime's.
    let bodies: Cow<[NativeBody]> = match input.custom_strategy {
        true => input.runtime.iter().cloned().chain(hooks::bodies(input.program)).collect(),
        false => input.runtime.into(),
    };
    let runtime: HashMap<&str, usize> = bodies.iter().enumerate().map(|(i, b)| (b.name.as_str(), i)).collect();
    let rt_label: HashMap<Label, usize> = bodies.iter().enumerate().filter_map(|(i, b)| Some((b.entry?, i))).collect();

    // The C module's functions, types, table and memory come first.
    let c_module = input.c.as_ref().map(|c| Linked::parse(c.module)).transpose()?;
    let web = input.c.as_ref().is_some_and(|c| c.web);
    let wasi_func: Vec<u32> = match &c_module {
        None => (0..WASI.len() as u32).collect(),
        Some(m) if web => WASI.iter().map(|(name, ..)| m.func(&format!("{WASI_PREFIX}{name}")).map(|f| f.0)).collect::<Result<_, _>>()?,
        Some(m) => WASI
            .iter()
            .map(|(name, ..)| m.imports.iter().find(|(from, n, _)| from == "wasi_snapshot_preview1" && n == name).map(|i| i.2).ok_or_else(|| format!("the linked C library does not import WASI's `{name}`")))
            .collect::<Result<_, _>>()?,
    };
    // What starts a thread, and sleeps and wakes on a word.
    let threads = match &c_module {
        _ if !input.threads => None,
        None => Some(ThreadOps { spawn: WASI.len() as u32, wait: None, notify: None }),
        Some(m) if web => {
            let f = |name: &str| m.func(name).map(|f| f.0);
            Some(ThreadOps { spawn: f("coil_web_spawn")?, wait: Some(f("coil_web_wait")?), notify: Some(f("coil_web_notify")?) })
        }
        Some(_) => return Err("C with threads (package it for wasm32-wasip1)".to_string()),
    };
    let first = c_module.as_ref().map_or(WASI.len() as u32 + u32::from(threads.is_some()), Linked::next_func);
    let (sp, depth) = match &c_module {
        None => (0, 1),
        Some(m) => (m.global("__stack_pointer")?, m.n_globals),
    };
    // With threads: the running one's block (`coil_wasm_state`).
    let own_state = depth + 1;
    let data_base = c_module.as_ref().map_or(input.stack.top, |m| (m.memory_pages * 65536) as u32);
    let table_base = c_module.as_ref().map_or(1, Linked::table_base);

    let mut refused: Vec<String> = Vec::new();
    if inside {
        // No C is there.
        for b in &mut all {
            if b.mir.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, MirInst::ExternCall { .. } | MirInst::Ffi { .. })) {
                b.mir = refused_body(&b.mir, refused.len());
                refused.push("no C function can be called".to_string());
            }
        }
    }
    let program = &all[..];
    // The C signatures the program calls with, each a function.
    let mut c_calls: Vec<(compiler::native_mir::MirExternSig, Call)> = Vec::new();
    // The wasm types each C function is called with: two declarations of one
    // may differ (#3776). Each has a table slot of its own.
    let mut c_types: HashMap<String, Vec<FuncType>> = HashMap::new();
    let mut extern_slots = HashMap::new();
    for sig in program.iter().flat_map(|b| &b.mir.blocks).flat_map(|b| &b.insts).filter_map(|i| if let MirInst::ExternCall { sig, .. } = i { Some(sig) } else { None }) {
        let key = emit::extern_key(sig);
        let k = match c_calls.iter().position(|(s, _)| *s == key) {
            Some(k) => k,
            None => match Call::of(sig).and_then(|c| c.c_type().map(|_| c)) {
                Ok(c) => {
                    c_calls.push((key, c));
                    c_calls.len() - 1
                }
                Err(why) => {
                    gaps.insert(why);
                    continue;
                }
            },
        };
        let ty = c_calls[k].1.c_type()?.0;
        let types = c_types.entry(sig.symbol.clone()).or_default();
        let slot = types.iter().position(|t| *t == ty).unwrap_or_else(|| {
            types.push(ty);
            types.len() - 1
        });
        if slot > 0 {
            extern_slots.insert(compiler::native_mir::MirExternSig::clone(sig), slot as u32);
        }
    }
    let ffi = program.iter().flat_map(|b| &b.mir.blocks).flat_map(|b| &b.insts).any(|i| matches!(i, MirInst::ExternCall { .. } | MirInst::Ffi { .. }));
    let callbacks: BTreeSet<u32> = c_calls.iter().flat_map(|(_, c)| c.callbacks()).collect();

    // Function indices: the WASI imports, a thunk per helper, a function
    // per C signature, then the program's functions from `fold_mul` on,
    // then the runtime's.
    let helpers = helper_list();
    let helper_idx: HashMap<&'static str, u32> = helpers.iter().enumerate().map(|(i, h)| (h.0, first + i as u32)).collect();
    let first_call = first + helpers.len() as u32;
    let fold_mul = first_call + c_calls.len() as u32;
    // Globals: the shadow stack pointer and the stack budget.
    let mut env = emit::Env::new(helper_idx.clone(), emit::Globals { custom_strategy: input.custom_strategy, fold_mul, depth, sp, data_at: data_base });
    env.externs = c_calls.iter().enumerate().map(|(k, (sig, _))| (sig.clone(), first_call + k as u32)).collect();
    env.extern_slots = extern_slots;
    env.threads = input.threads;
    let traces = input.memory.traces();
    env.traces = traces;
    env.cycles = input.cycles && !traces;
    env.capped = inside;
    let blocks: Blocks = match traces {
        true => &common::RUNTIME_TRACE_ALLOC,
        false if runtime.contains_key("coil_rt::hook_alloc_bytes") => &common::RUNTIME_EMBED_ALLOC,
        false => &[],
    };
    let mut l = lower_all(&mut env, program, &pcs);
    if inside && l.refused.iter().any(Option::is_some) {
        for (i, why) in l.refused.iter().enumerate() {
            if let Some(why) = why {
                all[i].mir = refused_body(&all[i].mir, refused.len());
                refused.push(why.clone());
            }
        }
        env.used.borrow_mut().clear();
        env.hosts.borrow_mut().clear();
        l = lower_all(&mut env, &all, &pcs);
    }
    let program = &all[..];
    for (b, why) in program.iter().zip(&l.refused) {
        if let Some(why) = why {
            gaps.insert(format!("`{}`: {why}", b.name));
        }
    }

    // What the program's code reaches of the runtime.
    let mut roots: Vec<usize> = Vec::new();
    let mut thunks: BTreeMap<&str, usize> = BTreeMap::new();
    for name in env.used.borrow().iter() {
        match name.as_str() {
            "coil_native_host" | "coil_native_inline_image" | "coil_native_probe" => {}
            "coil_native_defer_pc" => match runtime.get("coil_rt::defer") {
                Some(&i) => roots.push(i),
                None => {
                    gaps.insert("runtime body `coil_rt::defer`".to_string());
                }
            },
            n => match helper_body(n, &runtime) {
                Some(body) => {
                    let i = runtime[body.as_str()];
                    let h = helpers.iter().find(|h| h.0 == n).expect("a helper of the list");
                    thunks.insert(h.0, i);
                    roots.push(i);
                }
                // Where it is called it traps.
                None if inside => {}
                None => {
                    gaps.insert(format!("helper `{n}`"));
                }
            },
        }
    }
    let names_of: HashMap<usize, &str> = common::host_native_ids().map(|(n, id)| (id, n)).collect();
    let mut families: BTreeMap<usize, Vec<u16>> = BTreeMap::new();
    for &id in env.hosts.borrow().iter() {
        let name = names_of.get(&usize::from(id)).copied().unwrap_or("?");
        let body = common::RUNTIME_HOST_FAMILIES.iter().find(|(_, _, names)| names.contains(&name)).map(|(_, body, _)| *body);
        match body.and_then(|b| runtime.get(b).copied()) {
            // Tasks park their frames (`wasm_task_run`).
            // Threads run one after another where they are waited for
            // (`wasi_start`).
            Some(i) => {
                families.entry(i).or_default().push(id);
                roots.push(i);
            }
            None if inside => {}
            None => {
                gaps.insert(format!("host native `{name}`"));
            }
        }
    }
    let named = |name: &str, gaps: &mut BTreeSet<String>| -> Option<usize> {
        let i = runtime.get(name).copied();
        if i.is_none() {
            gaps.insert(format!("runtime body `{name}`"));
        }
        i
    };
    let wasi_start = named("coil_rt::wasi_start", &mut gaps);
    let wasi_exit = named("coil_rt::wasi_exit", &mut gaps);
    // A panic is reported by `finish`, which also runs the `defer`s it left.
    let report = runtime.get(common::RUNTIME_BODIES[0]).and(runtime.get(common::RUNTIME_BODIES[2])).copied();
    let shutdown = runtime.get(common::RUNTIME_BODIES[4]).copied();
    roots.extend([wasi_start, wasi_exit, report, shutdown].into_iter().flatten());
    if let Some(i) = runtime.get("coil_rt::init").copied() {
        roots.push(i);
    }
    // What the host calls after `_start`: the exported `extern fn`s, with
    // room for their strings, and a page's frames, which take the
    // scheduler only in a program that waits for one.
    let exported = !input.exports.is_empty();
    let frames = common::host_native_id("task_next_frame").is_some_and(|id| env.hosts.borrow().contains(&(id as u16)));
    let handles = input.exports.iter().any(|x| x.sig.params.iter().chain([&x.sig.ret]).any(|t| *t == common::ExportType::Handle));
    let when = |on: bool, name: &str, gaps: &mut BTreeSet<String>| if on { named(name, gaps) } else { None };
    let host_side = HostSide {
        embed: when(exported, "coil_rt::wasi_embed", &mut gaps),
        export: when(exported, "coil_rt::wasi_export", &mut gaps),
        release: when(handles, "coil_rt::wasi_handle_release", &mut gaps),
        malloc: when(exported, "coil_rt::wasi_malloc", &mut gaps),
        free: when(exported, "coil_rt::wasi_free", &mut gaps),
        ask: named("coil_rt::wasi_drive_ask", &mut gaps),
        driven: named("coil_rt::wasi_driven", &mut gaps),
        drive: when(frames, "coil_rt::wasi_drive", &mut gaps),
        frame: when(frames, "coil_rt::wasi_frame", &mut gaps),
    };
    roots.extend(host_side.all());
    if inside {
        for body in common::RUNTIME_INSIDE_BODIES {
            roots.extend(named(body, &mut gaps));
        }
    }
    // The cycle collector, in a program whose types can close a cycle, or
    // the tracing one: the runtime calls it through the table (`RT_CYCLES`).
    let cycles = match traces {
        true => named(common::RUNTIME_BODIES[6], &mut gaps),
        false => input.cycles.then(|| runtime.get(common::RUNTIME_BODIES[5]).copied()).flatten(),
    };
    roots.extend(cycles);
    // A program with threads: `thread_free` and `thread_main`, which the
    // runtime calls through the table (`RT_THREAD_FREE`, `RT_THREAD_MAIN`).
    let threaded = runtime.get("coil_rt::host_thread").is_some_and(|i| families.contains_key(i));
    let thread_bodies = [common::RUNTIME_THREAD_BODIES[1], common::RUNTIME_THREAD_BODIES[0]].map(|b| runtime.get(b).copied().filter(|_| threaded));
    // The program's end runs or waits for the threads it left.
    let thread_exit = runtime.get(common::RUNTIME_THREAD_BODIES[2]).copied().filter(|_| threaded);
    roots.extend(thread_bodies.iter().chain([&thread_exit]).flatten());

    if ffi {
        for b in externs::BODIES.iter().chain(if callbacks.is_empty() { &[][..] } else { externs::CALLBACK_BODIES }) {
            roots.extend(named(b, &mut gaps));
        }
    }
    let thread_main = threads.as_ref().and_then(|_| named("coil_rt::wasm_thread", &mut gaps));
    roots.extend(thread_main);

    // The bodies reached, through calls, the C functions the wasi block
    // stands in for, and the bodies whose address is taken.
    let mut reached: Vec<usize> = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let mut code_bodies: BTreeSet<usize> = cycles.into_iter().chain(thread_bodies.iter().flatten().copied()).collect();
    let mut stack: Vec<(usize, usize)> = roots.iter().map(|&r| (r, usize::MAX)).collect();
    let mut from: HashMap<usize, usize> = HashMap::new();
    while let Some((i, parent)) = stack.pop() {
        if !seen.insert(i) {
            continue;
        }
        from.insert(i, parent);
        reached.push(i);
        if c_module.is_some() && externs::C_BODIES.contains(&bodies[i].name.as_str()) {
            continue;
        }
        let f = &bodies[i].mir;
        let path = || {
            let mut p = vec![bodies[i].name.as_str()];
            let mut at = parent;
            while at != usize::MAX && p.len() < 32 {
                p.push(bodies[at].name.as_str());
                at = from.get(&at).copied().unwrap_or(usize::MAX);
            }
            p.join(" <- ")
        };
        for inst in f.blocks.iter().flat_map(|b| &b.insts) {
            match inst {
                MirInst::Call { target, .. } => match rt_label.get(target) {
                    Some(&j) => stack.push((j, i)),
                    None => {
                        gaps.insert(format!("`{}` calls outside the runtime", f.name));
                    }
                },
                MirInst::ExternCall { sig, .. } => match extern_kind(&bodies[i].name, &sig.symbol, &runtime, blocks) {
                    Extern::Shim(j) => stack.push((j, i)),
                    Extern::Code(name) => match runtime.get(format!("coil_rt::{name}").as_str()) {
                        Some(&j) => {
                            code_bodies.insert(j);
                            stack.push((j, i));
                        }
                        None => {
                            gaps.insert(format!("`{}`: no body `coil_rt::{name}`", sig.symbol));
                        }
                    },
                    Extern::Missing => {
                        gaps.insert(match std::env::var_os("COIL_WASM_REACH") {
                            Some(_) => format!("C function `{}` (in {})", sig.symbol, path()),
                            None => format!("C function `{}` (in `{}`)", sig.symbol, f.name),
                        });
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
    reached.sort_unstable();
    if !gaps.is_empty() {
        return Err(gaps.into_iter().collect::<Vec<_>>().join("\n"));
    }

    // The runtime's functions after the program's, then the module's own.
    let mut next = fold_mul + 1 + l.funcs.len() as u32 * 2;
    let mut rt_func: HashMap<usize, u32> = HashMap::new();
    for &i in &reached {
        rt_func.insert(i, next);
        next += 1;
    }
    let hash_func = next;
    let umulh_func = next + 1;
    let start_func = next + 2;
    let host_func = next + 3;

    // The function table: 0 is no function; the program's entries, then the
    // runtime's bodies whose address is taken.
    let mut elems: Vec<u32> = Vec::new();
    let mut entry_index: HashMap<usize, u32> = HashMap::new();
    for (i, _) in &l.funcs {
        let f = l.callees[*i].func.expect("a compiled body has a function");
        entry_index.insert(*i, table_base + elems.len() as u32);
        elems.push(f + 1);
    }
    let mut code_index: HashMap<usize, u32> = HashMap::new();
    for &j in &code_bodies {
        code_index.insert(j, table_base + elems.len() as u32);
        elems.push(rt_func[&j]);
    }
    // The C functions the program calls, through an adapter where its
    // declaration has other types, and a C function per callback.
    let mut adapters: Vec<(FuncType, Vec<u8>)> = Vec::new();
    let mut linked: Vec<(&str, &str, u32)> = Vec::new();
    // With threads a function that runs one, and WASI's start function,
    // which copies the data in.
    let extra = host_func
        + host_side.count(input)
        + match (web, input.threads) {
            (true, threads) => 2 + u32::from(threads),
            (false, true) => 2,
            (false, false) => 0,
        };
    for (stem, symbol) in input.c.iter().flat_map(|c| c.functions) {
        let m = c_module.as_ref().expect("its module");
        let (index, actual) = m.func(symbol).map_err(|_| format!("the C function `{symbol}` of `{stem}` is not in the linked module (is it in the library `--link-static` names?)"))?;
        linked.push((stem, symbol, table_base + elems.len() as u32));
        let types = c_types.get(symbol.as_str()).map_or(&[][..], Vec::as_slice);
        if types.is_empty() {
            elems.push(index);
        }
        for d in types {
            if d == actual {
                elems.push(index);
                continue;
            }
            let body = ccall::adapter_body(d, actual, index).ok_or_else(|| format!("the C function `{symbol}` of `{stem}` is `{actual:?}` on wasm32, which its declaration (`{d:?}`) cannot call: declare its C types"))?;
            adapters.push((d.clone(), body));
            elems.push(extra + adapters.len() as u32 - 1);
        }
    }
    // Slot 0 holds no function: a call would trap.
    linked.extend(input.c.iter().flat_map(|c| c.uncalled).map(|(stem, symbol)| (stem.as_str(), symbol.as_str(), 0)));
    // Emscripten's C library calls it through the table.
    let thread_slot = (web && input.threads).then(|| {
        elems.push(host_func + host_side.own() + 2);
        table_base + elems.len() as u32 - 1
    });
    let mut thunks_of: Vec<(u32, u32, u32)> = Vec::new();
    for &aux in &callbacks {
        for pc in callback_functions(program, &pcs, aux) {
            let (ty, body) = externs::thunk(pc, aux, sp, rt_func[&runtime["coil_rt::callback"]]).ok_or("a callback signature")?;
            adapters.push((ty, body));
            thunks_of.push((pc, aux, table_base + elems.len() as u32));
            elems.push(extra + adapters.len() as u32 - 1);
        }
    }

    // The data, past the emitter's own.
    let mut d = Data { base: data_base, bytes: Vec::new() };
    for w in &l.data {
        d.bytes.extend_from_slice(&w.to_le_bytes());
    }
    use coil_runtime::layout;
    let ctx = d.zeros(16, rt_layout::NATIVE_CTX_BYTES);
    let mut trace = vec![0u8; 8 + 4 * layout::COIL_RT_TRACE_SITES as usize];
    trace[4..8].copy_from_slice(&layout::COIL_RT_TRACE_SITES.to_le_bytes());
    let trace = d.put(16, &trace);
    let statics_n = static_slots(program).max(input.static_slots);
    let statics = d.zeros(16, 8 * statics_n.max(1));
    let mut rt = vec![0u8; layout::COIL_RT_CLASSES + 4 * layout::COIL_RT_MAX_CLASSES + layout::COIL_RT_TAIL];
    for (i, size) in layout::class_slots().iter().enumerate() {
        rt[layout::COIL_RT_CLASSES + 4 * i..][..4].copy_from_slice(&size.to_le_bytes());
    }
    let o = input.options;
    for (i, v) in [o.capacity, o.gc_threshold, o.growth_factor, o.max_depth].into_iter().enumerate() {
        rt[layout::COIL_RT_OPTIONS + 8 * i..][..8].copy_from_slice(&v.min(1 << 62).to_le_bytes());
    }
    let rt = d.put(16, &rt);
    let heap = d.zeros(16, rt_layout::HEAP_BYTES);
    let (plain, wide) = common::rt_layout::class_plans(input.class_kinds);
    if !plain.is_empty() {
        let bytes: Vec<u8> = plain.iter().chain(&wide).flat_map(|w| w.to_le_bytes()).collect();
        let table = d.put(8, &bytes);
        let [at, wide_at, len] = common::rt_layout::HEAP_CLASS_TABLES.map(|o| o as u32);
        d.word(heap + len, plain.len() as u64);
        d.word(heap + at, u64::from(table));
        d.word(heap + wide_at, u64::from(table) + 4 * plain.len() as u64);
    }
    let counts = d.zeros(16, rt_layout::COUNTS_BYTES);
    let bumps = d.zeros(16, layout::COIL_RT_MAX_CLASSES * rt_layout::BUMP_BYTES as usize);
    let global = d.zeros(16, layout::RT_GLOBAL_BYTES);
    let state = d.zeros(16, STATE_BYTES);
    let environ = d.zeros(8, 8);
    let exports = d.zeros(8, 8);
    let messages = d.text_table(common::RUNTIME_TEXTS.iter().map(|(_, t)| Some(*t)));
    // The host natives a `#[realtime]` call should not make, by id.
    if program.iter().any(|b| b.mir.blocks.iter().flat_map(|bl| &bl.insts).any(|i| matches!(i, MirInst::HostInvoke { native_id, .. } if *native_id == common::REALTIME_ENTER_ID))) {
        let names = d.text_table((0..common::HOST_NATIVES.len()).map(common::host_may_block));
        d.word(rt + layout::COIL_RT_BLOCKING as u32, u64::from(names));
    }
    // `pow`'s tables, when a body reached reads them.
    let calls = |i: &usize, name: &str| bodies[*i].mir.blocks.iter().flat_map(|b| &b.insts).any(|x| matches!(x, MirInst::ExternCall { sig, .. } if sig.symbol == name));
    let pow = match reached.iter().any(|i| calls(i, "coil_wasm_pow_tables")) {
        true => d.put(8, &crate::pow_data::POW_TABLES.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>()),
        false => 0,
    };
    // The program's strings as objects, and the table of their addresses.
    let mut string_addrs = Vec::with_capacity(input.strings.len());
    for text in input.strings {
        let (mut image, at) = common::rt_layout::static_string_image(text);
        if let Some(at) = at {
            let bytes = d.put(1, text.as_bytes());
            image[at..at + 8].copy_from_slice(&u64::from(bytes).to_le_bytes());
        }
        string_addrs.push(d.put(16, &image));
    }
    let strings: Vec<u8> = string_addrs.iter().flat_map(|&a| u64::from(a).to_le_bytes()).collect();
    let strings = d.put(8, if strings.is_empty() { &[0; 8] } else { &strings });
    let constants = (!input.constants.is_empty()).then(|| d.put(8, &input.constants.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>()));
    let texts = report_table(&mut d, &l.sites, input.debug);
    // Each body's pad, by the body's entry id: its table index (0: none).
    let mut pads = vec![0u8; 4 * next_pc as usize + 4];
    for &(body, pad) in &pad_of {
        if let (Some(&pc), Some(&k)) = (pcs.get(&program[body].name), entry_index.get(&pad)) {
            pads[4 * pc as usize..][..4].copy_from_slice(&k.to_le_bytes());
        }
    }
    let pads = d.put(8, &pads);
    // The entries, as `rt_layout::entry` lays them out.
    let entry_bytes = rt_layout::entry::BYTES;
    let by_label: HashMap<Label, usize> = program.iter().enumerate().filter_map(|(i, b)| Some((b.entry?, i))).collect();
    let mut table = Vec::new();
    for (i, _) in &l.funcs {
        let b = &program[*i];
        let Some(&pc) = pcs.get(&b.name) else { continue };
        let at = table.len();
        table.resize(at + entry_bytes, 0);
        table[at..at + 4].copy_from_slice(&pc.to_le_bytes());
        let n = b.mir.params.len() as u16;
        table[at + 4..at + 6].copy_from_slice(&n.to_le_bytes());
        table[at + 6..at + 8].copy_from_slice(&n.to_le_bytes());
        table[at + 8] = if b.mir.ret_hi_ty.is_some() { 2 } else { 1 };
        table[at + rt_layout::entry::GENERATOR] = u8::from(compiler::native_mir::is_generator(&b.mir));
        table[at + rt_layout::entry::CLEANUP] = u8::from(b.mir.cleanup.is_some());
        let twin = b.mir.pair_twin.and_then(|t| by_label.get(&t)).filter(|&&t| {
            let tb = &program[t];
            l.callees[t].func.is_some() && tb.mir.ret_hi_ty.is_some() && tb.mir.ret_more_tys.is_empty() && tb.mir.params.len() == b.mir.params.len()
        });
        let twin = twin.and_then(|&t| pcs.get(&program[t].name)).map_or(0, |&pc| pc + 1);
        let off = rt_layout::entry::TWIN;
        table[at + off..at + off + 4].copy_from_slice(&twin.to_le_bytes());
        let off = rt_layout::entry::CODE;
        table[at + off..at + off + 8].copy_from_slice(&u64::from(entry_index[i]).to_le_bytes());
    }
    let n_entries = table.len() / entry_bytes;
    let entries = d.put(8, if table.is_empty() { &[0; 8] } else { &table });

    // What a test run writes and reads.
    let mut test = Test {
        starts: program.iter().enumerate().filter_map(|(i, b)| Some((coil_runtime::case_number(&b.name)?, *entry_index.get(&i)?))).collect(),
        probes_len: program.iter().flat_map(|b| &b.mir.blocks).flat_map(|b| &b.insts).filter_map(|i| if let MirInst::Probe { id, .. } = i { Some(*id as usize + 1) } else { None }).max().unwrap_or(0),
        ..Test::default()
    };
    if test.probes_len != 0 {
        test.probes = d.zeros(16, 4 * test.probes_len);
    }
    if let (false, Some(start)) = (test.starts.is_empty(), input.start) {
        let main = program.iter().position(|b| b.name == start).and_then(|i| entry_index.get(&i));
        test.start = d.put(8, &main.copied().unwrap_or(0).to_le_bytes());
    }

    // The context and the runtime's state, filled as `main` fills them.
    for (at, v) in [
        (rt_layout::NATIVE_CTX_TRACE, u64::from(trace)),
        (rt_layout::NATIVE_CTX_STATICS, u64::from(statics)),
        (rt_layout::NATIVE_CTX_STATICS_LEN, statics_n as u64),
        (rt_layout::NATIVE_CTX_STRING_CACHE, u64::from(strings)),
        (rt_layout::NATIVE_CTX_STRINGS_LEN, input.strings.len() as u64),
        (rt_layout::NATIVE_CTX_RT, u64::from(rt)),
        (rt_layout::NATIVE_CTX_HEAP, u64::from(heap)),
        (rt_layout::NATIVE_CTX_ALLOC_COUNTS, u64::from(counts)),
        (rt_layout::NATIVE_CTX_ALLOC_BUMPS, u64::from(bumps)),
    ] {
        d.word(ctx + at as u32, v);
    }
    // How objects are born (`RT_BORN`), as `define_coil_main` says: under
    // the arena and with nothing freed no count change touches them, and
    // the tracing collector's are also marked its own.
    let born = match input.memory {
        common::MemoryStrategy::Counting => 0,
        common::MemoryStrategy::Arena | common::MemoryStrategy::NoFree => 1,
        common::MemoryStrategy::MarkSweep => 2,
    };
    d.word(rt + layout::COIL_RT_BORN as u32, born);
    if let Some(c) = cycles {
        d.word(rt + layout::COIL_RT_CYCLES as u32, u64::from(code_index[&c]));
    }
    for (body, at) in thread_bodies.iter().zip([layout::COIL_RT_THREADS, layout::COIL_RT_THREADS + 8]) {
        if let Some(b) = body {
            d.word(rt + at as u32, u64::from(code_index[b]));
        }
    }
    d.word(rt + 88, u64::from(entries));
    d.word(rt + 96, n_entries as u64);
    d.word(rt + 152, u64::from(texts));
    d.word(rt + layout::COIL_RT_TASK_MAIN as u32 + 48, u64::from(messages));
    if let Some(c) = constants {
        d.word(rt + layout::COIL_RT_TASK_MAIN as u32 + 32, u64::from(c));
        d.word(rt + layout::COIL_RT_TASK_MAIN as u32 + 40, input.constants.len() as u64);
    }
    if !input.structs.is_empty() {
        let rows: Vec<u64> = input.structs.iter().map(|s| u64::from(d.words(&s.runtime_row()))).collect();
        let table = d.words(&rows);
        d.word(rt + layout::COIL_RT_STRUCTS as u32, u64::from(table));
    }
    if !linked.is_empty() {
        let mut rows = Vec::with_capacity(linked.len() * 3);
        for &(stem, symbol, index) in &linked {
            rows.extend([u64::from(d.text(stem.as_bytes())), u64::from(d.text(symbol.as_bytes())), u64::from(index)]);
        }
        let table = d.words(&rows);
        d.word(rt + layout::COIL_RT_LINKED as u32, u64::from(table));
        d.word(rt + layout::COIL_RT_LINKED as u32 + 8, linked.len() as u64);
    }
    if !thunks_of.is_empty() {
        let rows: Vec<u64> = thunks_of.iter().flat_map(|&(pc, aux, index)| [u64::from(pc), u64::from(aux), u64::from(index)]).collect();
        let table = d.words(&rows);
        d.word(rt + layout::COIL_RT_THUNKS as u32, u64::from(table));
        d.word(rt + layout::COIL_RT_THUNKS as u32 + 8, thunks_of.len() as u64);
    }
    // The C allocator's memory starts past the data, and is its own up to
    // the end of the first pages.
    let brk = d.end().next_multiple_of(64);
    let pages = u64::from(brk).div_ceil(65536) + 1;
    d.word(state, u64::from(brk));
    d.word(state + STATE_END, pages * 65536);

    // The runtime's bodies.
    let mut types = Types { base: c_module.as_ref().map_or(0, |m| m.types.len() as u32), list: Vec::new() };
    let spawn_type = types.of(vec![enc::I32], vec![enc::I32]);
    let wasi_types: Vec<u32> = WASI.iter().map(|&(_, p, errno)| types.of(p.to_vec(), if errno { vec![enc::I32] } else { vec![] })).collect();
    let addrs = Addrs { global, state, environ, exports, messages, pow, ctx };
    let calls_out = calls_out(&bodies, &reached, &runtime, &rt_label, blocks);
    let rt_env = RtEnv { runtime_idx: &runtime, rt_label: &rt_label, rt_func: &rt_func, code_index: &code_index, addrs, hash_func, umulh_func, sp, wasi: &wasi_func, cycles: env.cycles, depth: env.depth, park: env.park, traces, blocks, calls_out: &calls_out, threads, own_state, thread_slot };
    let mut rt_code: Vec<(u32, Vec<u8>)> = Vec::new();
    for &i in &reached {
        let b = &bodies[i];
        if let Some(m) = &c_module
            && let Some(code) = externs::own_body(&b.name, &|s| m.func(s).ok().map(|f| f.0))
        {
            rt_code.push((types.words(b.mir.params.len()), code));
            continue;
        }
        let code = RtLower::new(&rt_env, i, &b.mir, &mut types).and_then(RtLower::lower).map_err(|e| format!("runtime body `{}`: {e}", b.name))?;
        rt_code.push((types.words(b.mir.params.len()), code));
    }

    // The helpers' thunks: the helper's wasm types onto the body's words.
    let mut thunk_code: Vec<(u32, Vec<u8>)> = Vec::new();
    for (name, params, results) in &helpers {
        let ty = types.of(params.clone(), results.clone());
        let mut c = Code::default();
        let mut locals = vec![0u8];
        match *name {
            "coil_native_host" => {
                for (&fam, ids) in &families {
                    for (k, id) in ids.iter().enumerate() {
                        c.local_get(1).i64_const(i64::from(*id)).raw(enc::I64_EQ);
                        if k > 0 {
                            c.raw(enc::I32_OR);
                        }
                    }
                    c.if_();
                    for (k, p) in params.iter().enumerate() {
                        c.local_get(k as u32);
                        widen(&mut c, *p);
                    }
                    c.call(rt_func[&fam]).ret().end();
                }
                c.unreachable();
            }
            // `(ctx, pc, homes, n)`: `coil_rt::defer` with the pad of the
            // body `pc` names.
            "coil_native_defer_pc" if env.used.borrow().contains(*name) => {
                let defer = runtime["coil_rt::defer"];
                c.local_get(0).raw(enc::I64_EXTEND_I32_U);
                c.local_get(1).raw(enc::I32_WRAP_I64).i32_const(2).raw(enc::I32_SHL).i32_load(pads).raw(enc::I64_EXTEND_I32_U);
                c.local_get(2).raw(enc::I64_EXTEND_I32_U).local_get(3);
                c.call(rt_func[&defer]).drop_();
            }
            // `(ctx, id)`: one more hit.
            "coil_native_probe" if test.probes_len != 0 => {
                for _ in 0..2 {
                    c.local_get(1).raw(enc::I32_WRAP_I64).i32_const(2).raw(enc::I32_SHL);
                }
                c.i32_load(test.probes).i32_const(1).raw(enc::I32_ADD).i32_store(test.probes);
                c.i64_const(0);
            }
            // No shape is allocated in place: each goes to `alloc`.
            "coil_native_inline_image" => {
                c.i64_const(0);
            }
            _ => match thunks.get(name) {
                Some(&i) => {
                    let n = bodies[i].mir.params.len();
                    if n != params.len() {
                        return Err(format!("helper `{name}` takes {} words, its body `{}` {n}", params.len(), bodies[i].name));
                    }
                    for (k, p) in params.iter().enumerate() {
                        c.local_get(k as u32);
                        widen(&mut c, *p);
                    }
                    c.call(rt_func[&i]);
                    match results.as_slice() {
                        [] => {
                            c.drop_();
                        }
                        [enc::F64] => {
                            c.raw(enc::F64_REINTERPRET_I64);
                        }
                        [enc::I32] => {
                            c.raw(enc::I32_WRAP_I64);
                        }
                        _ => {}
                    }
                }
                None => {
                    c.unreachable();
                }
            },
        }
        c.end();
        locals.extend_from_slice(&c.b);
        thunk_code.push((ty, locals));
    }

    let around = externs::Calls { rt: &|name| rt_func[&runtime[name]], sp, bail: common::rt_layout::NATIVE_CTX_BAIL as u32, calls_back: !callbacks.is_empty() };
    for (_, call) in &c_calls {
        let c_ty = call.c_type()?.0;
        let c_ty = types.of(c_ty.params, c_ty.results);
        let own = call.own_type();
        thunk_code.push((types.of(own.params, own.results), call.body(&around, c_ty)?));
    }

    let state_reset = |c: &mut Code| {
        c.i32_const(state as i32).global_set(own_state);
    };
    // `_start`: the C library's setup, the runtime's, the program's start, the report of a
    // panic, what is owed at the end, and the exit.
    let mut c = Code::default();
    let start = match input.start {
        Some(start) => Some(program.iter().position(|b| b.name == start).ok_or("the program has no native start")?),
        None => None,
    };
    if let Some(start) = start {
    if let Some(m) = &c_module
        && !web
        && let Ok((f, _)) = m.func("__wasm_call_ctors")
    {
        c.call(f);
    }
    let (ws, we) = (rt_func[&wasi_start.expect("checked")], rt_func[&wasi_exit.expect("checked")]);
    c.i64_const(i64::from(ctx)).call(ws).i64_eqz().if_();
    c.i64_const(1).call(we).drop_().end();
    let start_entry = l.callees[start].func.ok_or("the program's start did not compile")? + 1;
    let driven = rt_func[&host_side.driven.expect("checked")];
    if let Some(drive) = host_side.drive {
        // A page drives the frames: `main` is a task, and this its first.
        c.call(driven).i64_eqz().i32_eqz().if_();
        if let Some(e) = host_side.embed {
            c.i64_const(i64::from(ctx)).call(rt_func[&e]).drop_();
        }
        c.i64_const(i64::from(ctx)).i64_const(i64::from(entry_index[&start])).call(rt_func[&drive]);
        c.i64_const(0).raw(enc::I64_LT_S).if_();
        c.i64_const(1).call(we).drop_().end();
        c.ret().end();
    }
    c.i64_const(i64::from(ctx)).i64_const(0);
    match test.start {
        0 => {
            c.call(start_entry);
        }
        word => {
            c.i32_const(word as i32).i32_load(0).raw(0x11);
            uleb(&mut c.b, u64::from(types.words(2)));
            c.b.push(0);
        }
    }
    c.drop_();
    c.i32_const(ctx as i32).i64_load(common::rt_layout::NATIVE_CTX_BAIL as u32).i64_eqz().i32_eqz().local_set(0);
    if let Some(e) = host_side.embed {
        // The host calls the program's `extern fn`s from here on.
        c.local_get(0).i32_eqz().if_();
        c.i64_const(i64::from(ctx)).call(rt_func[&e]).drop_().ret().end();
    }
    if let Some(r) = report {
        c.local_get(0).if_();
        c.i64_const(i64::from(ctx)).i64_const(i64::from(texts)).call(rt_func[&r]).drop_();
        c.end();
    }
    if let Some(s) = shutdown {
        c.i64_const(i64::from(ctx)).call(rt_func[&s]).drop_();
    }
    if let Some(e) = thread_exit {
        c.i64_const(i64::from(ctx)).call(rt_func[&e]).drop_();
    }
    // The page that drives a program without frames calls on.
    c.local_get(0).i32_eqz().call(driven).i64_eqz().i32_eqz().raw(enc::I32_AND).if_().ret().end();
    c.local_get(0).raw(enc::I64_EXTEND_I32_U).call(we).drop_();
    }
    c.end();
    let mut start_code = vec![1, 1, enc::I32];
    start_code.extend_from_slice(&c.b);
    let start_ty = types.of(vec![], vec![]);

    // The program's functions' types.
    let entry_ty = types.words(2);
    let fold_ty = types.of(vec![enc::I64, enc::I64], vec![enc::I64]);
    let mut entries: HashMap<u32, u32> = HashMap::new();
    let mut own: Vec<u32> = Vec::new();
    let mut prog_code: Vec<(u32, Vec<u8>)> = vec![(fold_ty, emit::fold_mul_body())];
    let mut compiled = 0;
    for (i, code) in l.funcs {
        let b = &program[i];
        let cal = &l.callees[i];
        let func = cal.func.expect("a compiled body has a function");
        let bt = emit::body_type(cal.params, cal.words);
        prog_code.push((types.of(bt.params, bt.results), code));
        prog_code.push((entry_ty, emit::entry_body(&env, &b.mir, func)));
        compiled += 1;
        own.push(func);
        entries.extend(cal.pc.map(|pc| (pc, func + 1)));
    }
    let hash_ty = types.words(3);
    let umulh_ty = types.of(vec![enc::I64, enc::I64], vec![enc::I64]);

    let mut funcs: Vec<(u32, Vec<u8>)> = thunk_code;
    funcs.extend(prog_code);
    funcs.extend(rt_code);
    funcs.push((hash_ty, hash_bytes_body(fold_mul)));
    funcs.push((umulh_ty, umulh_body()));
    funcs.push((start_ty, start_code));
    let mut names: Vec<(String, u32)> = vec![("_start".to_string(), start_func)];
    let flush = match &c_module {
        Some(m) if web => Some(m.func("coil_web_flush")?.0),
        _ => None,
    };
    let mut host_functions = host_side.functions(ctx, &rt_func, flush);
    let runs = d.runs();
    let copy_in = |c: &mut Code, first: u32| {
        for (k, &(s, e)) in runs.iter().enumerate() {
            let segment = first + k as u32;
            c.i32_const((d.base + s as u32) as i32).i32_const(0).i32_const((e - s) as i32);
            c.fc(8);
            uleb(&mut c.b, u64::from(segment));
            c.raw(0).fc(9);
            uleb(&mut c.b, u64::from(segment));
        }
    };
    if let (Some(m), Some(flush)) = (&c_module, flush) {
        let mut first = Code::default();
        if input.threads {
            // The page's thread is the only one that runs constructors.
            copy_in(&mut first, m.data_segments()?);
            state_reset(&mut first);
        }
        host_functions.extend(web_start(m, pages, start_func, flush, first)?);
    }
    if let Some(run) = thread_main {
        // The thread of a block: on that block's stack, with the state in
        // it. The C library's stack comes back after.
        let mut c = Code::default();
        let b = u32::from(!web);
        c.global_get(sp).local_set(b + 1);
        c.local_get(b).i32_const(THREAD_BLOCK).raw(enc::I32_ADD).i32_const(-16).raw(enc::I32_AND).global_set(sp);
        c.local_get(b).global_set(own_state).i32_const(STACK_BUDGET).global_set(depth);
        c.local_get(b).raw(enc::I64_EXTEND_I32_U).call(rt_func[&run]).drop_();
        c.local_get(b + 1).global_set(sp);
        let (name, params, results) = if web {
            c.i32_const(0);
            ("", vec![enc::I32], vec![enc::I32])
        } else {
            ("wasi_thread_start", vec![enc::I32; 2], vec![])
        };
        c.end();
        let mut code = vec![1, 1, enc::I32];
        code.extend_from_slice(&c.b);
        let ty = FuncType { params, results };
        host_functions.push((name.to_string(), ty, code));
        if !web {
            // Each instance runs this first: one copies the data in.
            let mut c = Code::default();
            c.i32_const((state + DATA_IN) as i32).i32_const(0).i32_const(1).atomic(enc::ATOMIC_CAS32, 2).i32_eqz().if_();
            copy_in(&mut c, 0);
            c.end();
            state_reset(&mut c);
            c.end();
            let mut code = vec![0u8];
            code.extend_from_slice(&c.b);
            host_functions.push((String::new(), FuncType { params: vec![], results: vec![] }, code));
        }
    }
    // What JavaScript calls of Emscripten's own stays.
    let keep = |n: &str| if web { !n.starts_with("coil_") && !matches!(n, "main" | WEB_MAIN | CTORS) } else { n == "memory" };
    let taken = |n: &str| n == "memory" || c_module.as_ref().is_some_and(|m| keep(n) && m.exports.contains_key(n));
    for (name, ty, code) in host_functions.into_iter().chain(program_exports(input, &pcs, ctx, host_side.export.map(|e| rt_func[&e]))?) {
        if !name.is_empty() && (names.iter().any(|(n, _)| *n == name) || taken(&name)) {
            return Err(format!("`extern fn {name}` has the name of one of the module's own exports; rename it"));
        }
        names.push((name, host_func + names.len() as u32 - 1));
        funcs.push((types.of(ty.params, ty.results), code));
    }
    if first + funcs.len() as u32 != extra {
        return Err("the module's functions are not where they were counted".to_string());
    }
    for (ty, code) in adapters {
        funcs.push((types.of(ty.params, ty.results), code));
    }

    if web {
        // `main` is the start here.
        names.remove(0);
    }
    let init = names.iter().position(|(n, _)| n.is_empty()).map(|i| names.remove(i).1).filter(|_| !web);
    let module = match &c_module {
        None => assemble(&types, &wasi_types, &funcs, &elems, pages, &d, &names, init.map(|f| (f, spawn_type)), input.stack),
        Some(m) => {
            let funcs: Vec<(u32, Vec<u8>)> = funcs.into_iter().map(|(t, c)| (t - types.base, c)).collect();
            let data: Vec<(u32, &[u8])> = runs.iter().map(|&(s, e)| (d.base + s as u32, &d.bytes[s..e])).collect();
            m.absorb(&Absorb { types: &types.list, funcs: &funcs, table: &elems, globals: &[STACK_BUDGET, state as i32], exports: &names, data: &data, passive: input.threads, pages }, keep)?
        }
    };
    let inside = inside.then(|| Inside {
        ctx,
        statics,
        rt,
        texts,
        state,
        entries,
        runtime: rt_func.iter().map(|(&i, &f)| (bodies[i].name.clone(), f)).collect(),
        program: own,
        host: helper_idx["coil_native_host"],
        refused,
    });
    Ok(Output { module, program: compiled, runtime: reached.len(), inside, state, test })
}

/// The runtime's bodies behind what the host calls besides `_start`
/// (rt.coil's last wasi block).
struct HostSide {
    embed: Option<usize>,
    export: Option<usize>,
    release: Option<usize>,
    malloc: Option<usize>,
    free: Option<usize>,
    ask: Option<usize>,
    driven: Option<usize>,
    drive: Option<usize>,
    frame: Option<usize>,
}

impl HostSide {
    /// How many functions the host calls beside `_start`.
    fn count(&self, input: &Input) -> u32 {
        self.own() + if self.export.is_some() { input.exports.len() as u32 } else { 0 }
    }

    /// Those that are not the program's `extern fn`s ([`Self::functions`]).
    fn own(&self) -> u32 {
        [self.malloc, self.free, self.release, self.ask].iter().flatten().count() as u32 + 1
    }

    fn all(&self) -> impl Iterator<Item = usize> {
        [self.embed, self.export, self.release, self.malloc, self.free, self.ask, self.driven, self.drive, self.frame].into_iter().flatten()
    }

    /// The exports with their C types.
    /// `flush` writes out what Emscripten's JavaScript holds of a last line.
    fn functions(&self, ctx: u32, rt_func: &HashMap<usize, u32>, flush: Option<u32>) -> Vec<(String, FuncType, Vec<u8>)> {
        use enc::{I32, I64};
        let mut out = Vec::new();
        let mut add = |name: &str, params: &[u8], results: &[u8], build: &dyn Fn(&mut Code)| {
            let mut c = Code::default();
            build(&mut c);
            c.end();
            let mut code = vec![0u8];
            code.extend_from_slice(&c.b);
            out.push((name.to_string(), FuncType { params: params.to_vec(), results: results.to_vec() }, code));
        };
        let ctx = i64::from(ctx);
        if let Some(f) = self.malloc {
            add("coil_wasm_alloc", &[I32], &[I32], &|c| {
                c.local_get(0).raw(enc::I64_EXTEND_I32_U).call(rt_func[&f]).raw(enc::I32_WRAP_I64);
            });
        }
        if let Some(f) = self.free {
            add("coil_wasm_free", &[I32, I32], &[], &|c| {
                c.local_get(0).raw(enc::I64_EXTEND_I32_U).call(rt_func[&f]).drop_();
            });
        }
        if let Some(f) = self.release {
            add("coil_handle_release", &[I64], &[I32], &|c| {
                c.i64_const(ctx).local_get(0).call(rt_func[&f]).raw(enc::I32_WRAP_I64);
            });
        }
        if let Some(f) = self.ask {
            add("coil_wasm_drive_frames", &[], &[], &|c| {
                c.call(rt_func[&f]).drop_();
            });
        }
        add("coil_wasm_frame", &[], &[I32], &|c| match self.frame {
            Some(f) => {
                c.i64_const(ctx).call(rt_func[&f]).raw(enc::I32_WRAP_I64);
                if let Some(flush) = flush {
                    c.call(flush);
                }
            }
            None => {
                c.i32_const(0);
            }
        });
        out
    }
}

/// What Emscripten's JavaScript calls first and then: the C library's
/// constructors, and `main`.
const CTORS: &str = "__wasm_call_ctors";
const WEB_MAIN: &str = "__main_argc_argv";

/// Those two of a program added to Emscripten's module `m` with `pages` of
/// initial memory: the constructors run once the C library's heap starts
/// past the program's data, and `main` is `start` with its arguments.
/// `ctors` is what comes before all that.
fn web_start(m: &Linked, pages: u64, start: u32, flush: u32, mut ctors: Code) -> Result<Vec<(String, FuncType, Vec<u8>)>, String> {
    let end = u32::try_from(pages * 65536).map_err(|_| "the program does not fit in wasm32's memory")?;
    ctors.i32_const(end as i32).call(m.func("coil_web_reserve")?.0).call(m.func(CTORS)?.0).end();
    let mut main = Code::default();
    main.local_get(0).local_get(1).call(m.func("coil_web_args")?.0).call(start).call(flush).i32_const(0).end();
    let body = |c: Code| [&[0u8], c.b.as_slice()].concat();
    Ok(vec![
        (CTORS.to_string(), FuncType { params: vec![], results: vec![] }, body(ctors)),
        (WEB_MAIN.to_string(), FuncType { params: vec![enc::I32; 2], results: vec![enc::I32] }, body(main)),
    ])
}

/// Each `extern fn` of the program as a function of its C type that runs its
/// body through `coil_rt::wasi_export` (function `run`).
fn program_exports(input: &Input, pcs: &HashMap<String, u32>, ctx: u32, run: Option<u32>) -> Result<Vec<(String, FuncType, Vec<u8>)>, String> {
    let Some(func) = run else { return Ok(Vec::new()) };
    let mut out = Vec::with_capacity(input.exports.len());
    for x in input.exports {
        let &pc = pcs.get(&x.function).ok_or_else(|| format!("`extern fn {}` has no body", x.symbol))?;
        let word = x.sig.encode().ok_or_else(|| format!("`extern fn {}` has no C signature", x.symbol))?;
        let ty = exports::export_type(&x.sig);
        let code = exports::body(&ty, &exports::WasmExport { pc, sig: &x.sig }, word, exports::Entry { func, ctx }, 0);
        out.push((x.symbol.clone(), ty, code));
    }
    Ok(out)
}

/// A parameter of wasm type `t` as a word.
fn widen(c: &mut Code, t: u8) {
    match t {
        enc::I32 => {
            c.raw(enc::I64_EXTEND_I32_U);
        }
        enc::F64 => {
            c.raw(enc::I64_REINTERPRET_F64);
        }
        _ => {}
    }
}

/// The functions a callback argument of signature `aux` may name, by body
/// id: each the program uses as a value with nothing captured and of the
/// signature's parameters, or none (`u32::MAX`) for a signature with a
/// `userdata`, whose closure C passes back.
fn callback_functions(bodies: &[NativeBody], pcs: &HashMap<String, u32>, aux: u32) -> BTreeSet<u32> {
    let Some((params, _)) = common::decode_callback_sig(aux) else { return BTreeSet::new() };
    if externs::takes_closure(aux) {
        return BTreeSet::from([u32::MAX]);
    }
    let by_label: HashMap<Label, &NativeBody> = bodies.iter().filter_map(|b| Some((b.entry?, b))).collect();
    bodies
        .iter()
        .flat_map(|b| b.mir.blocks.iter().flat_map(|b| &b.insts))
        .filter_map(|i| match i {
            MirInst::CodePtr { target, .. }
            | MirInst::Alloc { kind: compiler::native_mir::MirAllocKind::Fn { target, .. } | compiler::native_mir::MirAllocKind::PolyFn { target }, .. } => by_label.get(target),
            _ => None,
        })
        // A function of no parameter takes the unit word.
        .filter(|b| b.mir.params.len() == params.len().max(1))
        .filter_map(|b| pcs.get(&b.name).copied())
        .collect()
}

/// The static slots `bodies` read or write: one past the last.
fn static_slots(bodies: &[NativeBody]) -> usize {
    bodies
        .iter()
        .flat_map(|b| b.mir.blocks.iter().flat_map(|b| &b.insts))
        .filter_map(|i| match *i {
            MirInst::LoadStatic { slot, .. } | MirInst::StoreStatic { slot, .. } => Some(slot as usize + 1),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// The panic report's table of texts (`coil-native`'s `report_table`).
fn report_table(d: &mut Data, sites: &[NativeSite], debug: &common::ProgramDebug) -> u32 {
    let mut texts: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut text = |d: &mut Data, bytes: Vec<u8>| -> u64 {
        if let Some(&a) = texts.get(&bytes) {
            return u64::from(a);
        }
        let a = d.text(&bytes);
        texts.insert(bytes, a);
        u64::from(a)
    };
    let mut words: Vec<u64> = Vec::new();
    for piece in ["panic: ", " at ", "\n", "  ... repeated ", " more times", "COIL_BACKTRACE"] {
        words.push(text(d, piece.as_bytes().to_vec()));
    }
    let digits: Vec<u8> = (b'0'..=b'9').flat_map(|c| [c, 0]).collect();
    words.push(text(d, digits[..19].to_vec()));
    words.push(common::rt_layout::TRAP_EXPLICIT);
    let traps = common::rt_layout::TRAP_BUDGET + 1;
    words.push(traps);
    for code in 0..traps {
        words.push(match common::rt_layout::trap_message(code) {
            Some(m) => text(d, m.as_bytes().to_vec()),
            None => 0,
        });
    }
    words.push(sites.len() as u64);
    let rendered: Vec<_> = sites.iter().map(|&s| common::native_site_report(debug, s)).collect();
    for r in &rendered {
        words.push(match &r.loc {
            Some(l) => text(d, l.as_bytes().to_vec()),
            None => 0,
        });
    }
    for r in &rendered {
        words.push(match r.lines.is_empty() {
            true => 0,
            false => text(d, r.lines.iter().flat_map(|l| l.bytes().chain(*b"\n")).collect()),
        });
    }
    for r in &rendered {
        words.push(u64::from(r.cold) | u64::from(r.worker) << 1 | u64::from(r.fork) << 2);
    }
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    d.put(8, &bytes)
}

/// What a C call of the runtime's is here.
enum Extern {
    /// A body of the wasi block (`coil_rt::wasi_<symbol>`).
    Shim(usize),
    /// A WASI import.
    Wasi(usize),
    /// Done in place: an operation of this module.
    Own,
    /// The address of `coil_rt::<name>` (`coil_rt_code_<name>`).
    Code(String),
    Missing,
}

/// The operations rt.coil declares for the backend to do in place.
const RT_OPS: &[&str] = &[
    "coil_rt_sdiv", "coil_rt_srem", "coil_rt_udiv", "coil_rt_urem", "coil_rt_umulh", "coil_rt_fadd", "coil_rt_fsub", "coil_rt_fmul", "coil_rt_fdiv", "coil_rt_fneg", "coil_rt_fcmp", "coil_rt_i2f",
    "coil_rt_f2i", "coil_rt_round32", "coil_rt_widen32", "coil_rt_narrow32", "coil_rt_hash_bytes", "coil_rt_global", "coil_rt_environ", "coil_rt_exports", "coil_rt_messages",
    "coil_wasm_grow", "coil_wasm_pages", "coil_wasm_copy", "coil_wasm_fill", "coil_wasm_state", "coil_wasm_trap",
    "coil_wasm_park_at", "coil_wasm_pow_tables", "coil_wasm_sp", "coil_wasm_shared", "coil_wasm_wait", "coil_wasm_notify", "coil_wasm_spawn",
];

/// The runtime's bodies in place of C's allocator, where the runtime's own
/// blocks are not C's: the tracing collector reads them
/// ([`common::RUNTIME_TRACE_ALLOC`]), and a strategy with byte hooks makes
/// them ([`common::RUNTIME_EMBED_ALLOC`]).
type Blocks = &'static [(&'static str, &'static str)];

/// What the C function `symbol` is to runtime body `of`, which takes its
/// `blocks` there, unless it is one that calls C's own allocator.
fn extern_kind(of: &str, symbol: &str, runtime: &HashMap<&str, usize>, blocks: Blocks) -> Extern {
    if let Some((_, body)) = blocks.iter().find(|(s, _)| *s == symbol)
        && !["coil_rt::clib_", "coil_rt::host_alloc_"].iter().any(|p| of.starts_with(p))
        && !common::RUNTIME_EMBED_ALLOC.iter().any(|(_, body)| *body == of)
    {
        return match runtime.get(body) {
            Some(&i) => Extern::Shim(i),
            None => Extern::Missing,
        };
    }
    if let Some(body) = hooks::body_of(symbol) {
        return runtime.get(body.as_str()).map_or(Extern::Missing, |&i| Extern::Shim(i));
    }
    if let Some(name) = symbol.strip_prefix(WASI_PREFIX) {
        return match WASI.iter().position(|(n, ..)| *n == name) {
            Some(i) => Extern::Wasi(i),
            None => Extern::Missing,
        };
    }
    if let Some(name) = symbol.strip_prefix("coil_rt_code_") {
        return Extern::Code(name.to_string());
    }
    if RT_OPS.contains(&symbol) || (symbol.starts_with("coil_rt_call") && symbol[12..].parse::<u32>().is_ok()) {
        return Extern::Own;
    }
    // `fmod` and `pow` of words: the wasi block's.
    let shim = match symbol {
        "coil_rt_fmod" => "coil_rt::wasi_fmod".to_string(),
        "coil_rt_pow" => "coil_rt::wasi_pow".to_string(),
        _ => format!("coil_rt::wasi_{symbol}"),
    };
    match runtime.get(shim.as_str()) {
        Some(&i) => Extern::Shim(i),
        None => Extern::Missing,
    }
}

/// Addresses the runtime's bodies name.
#[derive(Clone, Copy)]
struct Addrs {
    global: u32,
    state: u32,
    environ: u32,
    exports: u32,
    messages: u32,
    /// `pow`'s tables (0: the module has no `pow`).
    pow: u32,
    #[allow(dead_code)]
    ctx: u32,
}

/// The functions a threaded module calls to start a thread, and to sleep
/// and wake on a word where the instructions do not do (a page's thread may
/// not sleep).
#[derive(Clone, Copy)]
struct ThreadOps {
    spawn: u32,
    wait: Option<u32>,
    notify: Option<u32>,
}

/// What lowering a runtime body needs of the module.
struct RtEnv<'a> {
    cycles: bool,
    runtime_idx: &'a HashMap<&'a str, usize>,
    rt_label: &'a HashMap<Label, usize>,
    rt_func: &'a HashMap<usize, u32>,
    code_index: &'a HashMap<usize, u32>,
    addrs: Addrs,
    hash_func: u32,
    umulh_func: u32,
    sp: u32,
    /// The WASI functions' indices, as [`WASI`] lists them.
    wasi: &'a [u32],
    /// The global with the stack budget left.
    depth: u32,
    /// The context's offsets compiled parking reads ([`emit::Env::park`]).
    park: [u32; 7],
    /// The program's strategy is the tracing collector ([`crate::roots`]).
    traces: bool,
    blocks: Blocks,
    /// The bodies the program's code may run under ([`calls_out`]).
    calls_out: &'a HashSet<usize>,
    threads: Option<ThreadOps>,
    /// The global with the running thread's block.
    own_state: u32,
    /// The table's index of the function that runs a thread, for a C
    /// library that calls it.
    thread_slot: Option<u32>,
}

/// The runtime's bodies the program's code may run under, by index: the
/// ones a call through the table is in (a function value, a `drop`, a
/// task's or a thread's body, the collector), and those that call one of
/// them. So recursion may go through them, and a collection may find them
/// on the stack.
fn calls_out(bodies: &[NativeBody], reached: &[usize], runtime: &HashMap<&str, usize>, rt_label: &HashMap<Label, usize>, blocks: Blocks) -> HashSet<usize> {
    let mut out: HashSet<usize> = HashSet::new();
    loop {
        let n = out.len();
        for &i in reached {
            let f = &bodies[i].mir;
            if !out.contains(&i) && f.blocks.iter().flat_map(|b| &b.insts).any(|x| may_call_out(f, x, runtime, rt_label, blocks, &out)) {
                out.insert(i);
            }
        }
        if out.len() == n {
            return out;
        }
    }
}

/// Whether the program's code may run under op `i` of runtime body `f`,
/// `known` the bodies found so far it may ([`calls_out`]).
fn may_call_out(f: &MirFunc, i: &MirInst, runtime: &HashMap<&str, usize>, rt_label: &HashMap<Label, usize>, blocks: Blocks, known: &HashSet<usize>) -> bool {
    let body = |name: &str| runtime.get(name).is_some_and(|j| known.contains(j));
    match i {
        MirInst::Call { target, .. } => rt_label.get(target).is_some_and(|j| known.contains(j)),
        MirInst::ExternCall { sig, .. } => match extern_kind(&f.name, &sig.symbol, runtime, blocks) {
            Extern::Shim(j) => known.contains(&j),
            Extern::Own => sig.symbol.starts_with("coil_rt_call"),
            _ => false,
        },
        MirInst::HostInvoke { native_id, .. } => match *native_id {
            common::MEM_COUNT_SHARED_ID | common::MEM_RELEASE_WORD_ID => body("coil_rt::rc"),
            common::MEM_REGION_REFILL_ID | common::MEM_OS_MAP_ID..=common::MEM_OS_PAGE_SIZE_ID => body("coil_rt::host_mem"),
            _ => false,
        },
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Frame {
    If,
    Loop(usize),
    BlockBefore(usize),
}

/// One runtime body as a function of words: `(i64 ...) -> i64`.
struct RtLower<'a> {
    env: &'a RtEnv<'a>,
    f: &'a MirFunc,
    types: &'a mut Types,
    pos_of: Vec<usize>,
    cfg: Cfg,
    c: Code,
    ctx: Vec<Frame>,
    /// The constants values hold, as far as they are known.
    known: HashMap<ValueId, i64>,
    n_params: u32,
    /// Each value's local past the parameters ([`roots::share_locals`]).
    shared: Vec<u32>,
    phi_tmp: Vec<u32>,
    t0: u32,
    u0: u32,
    /// The words a collection must find, in a frame whose address is the
    /// `i32` local `u0 + 1` ([`crate::roots`]).
    roots: Option<Slots>,
    /// What a frame of this body takes of the stack budget, when the
    /// program's code may run under it: as a program body's does
    /// (`emit::Lower::frame_cost`), so recursion through the runtime comes to
    /// the check too, which the next program body makes.
    cost: Option<i32>,
    n_locals: u32,
}

impl<'a> RtLower<'a> {
    fn new(env: &'a RtEnv<'a>, body: usize, f: &'a MirFunc, types: &'a mut Types) -> Result<Self, String> {
        let max_id = f.blocks.iter().map(|b| b.id.0 as usize + 1).max().unwrap_or(0);
        let mut pos_of = vec![usize::MAX; max_id.max(f.entry.0 as usize + 1)];
        for (i, b) in f.blocks.iter().enumerate() {
            pos_of[b.id.0 as usize] = i;
        }
        let cfg = cfg::analyze(f, &pos_of, &[])?;
        let n_params = f.params.len() as u32;
        let (shared, values) = roots::share_locals(f, &pos_of, &cfg);
        let max_phis = f.blocks.iter().map(|b| b.insts.iter().filter(|i| matches!(i, MirInst::Phi { .. })).count()).max().unwrap_or(0) as u32;
        let base = n_params + values;
        let phi_tmp = (base..base + max_phis).collect();
        let t0 = base + max_phis;
        let mut known = HashMap::new();
        for b in &f.blocks {
            for i in &b.insts {
                if let MirInst::Const { dest, c } = i {
                    match *c {
                        MirConst::I64(k) => {
                            known.insert(*dest, k);
                        }
                        MirConst::Bool(b) => {
                            known.insert(*dest, i64::from(b));
                        }
                        MirConst::F64(_) => {}
                    }
                }
            }
        }
        let roots = match env.traces {
            true => Slots::of_runtime(f, &pos_of, |i| may_call_out(f, i, env.runtime_idx, env.rt_label, env.blocks, env.calls_out)),
            false => None,
        };
        let cost = env.calls_out.contains(&body).then_some(32 + 8 * (1 + t0 as i32 + 2));
        Ok(RtLower { roots, cost, env, f, types, pos_of, cfg, c: Code::default(), ctx: Vec::new(), known, n_params, shared, phi_tmp, t0, u0: t0 + 2, n_locals: t0 + 2 })
    }

    /// The local of value `v`: a parameter's own, else one past them that
    /// values which do not live at once share.
    fn l(&self, v: ValueId) -> u32 {
        match self.f.params.iter().position(|p| *p == v) {
            Some(k) => k as u32,
            None => self.n_params + self.shared[v.index()],
        }
    }

    fn get(&mut self, v: ValueId) {
        let l = self.l(v);
        self.c.local_get(l);
    }

    fn set(&mut self, v: ValueId) {
        let l = self.l(v);
        self.c.local_set(l);
        self.keep(v);
    }

    /// Write `v`'s local to its slot of the collector's frame, if it has
    /// one.
    fn keep(&mut self, v: ValueId) {
        if let Some(at) = self.roots.as_ref().and_then(|s| s.at(v)) {
            let l = self.l(v);
            self.c.local_get(self.u0 + 1).local_get(l).i64_store(at);
        }
    }

    /// The context: a body's first parameter.
    fn cx(&mut self) {
        self.c.local_get(0).raw(enc::I32_WRAP_I64);
    }

    fn lower(mut self) -> Result<Vec<u8>, String> {
        // Parameters that are not the body's own words stay zero.
        if let Some(cost) = self.cost {
            let d = self.env.depth;
            self.c.global_get(d).i32_const(cost).i32_sub().global_set(d);
        }
        if let Some(bytes) = self.roots.as_ref().map(Slots::bytes) {
            let sp = self.env.sp;
            self.c.global_get(sp).i32_const(bytes as i32).i32_sub().local_tee(self.u0 + 1).global_set(sp);
            self.c.local_get(self.u0 + 1).i32_const(0).i32_const(bytes as i32).fc(11).raw(0);
            for &p in &self.f.params {
                self.keep(p);
            }
        }
        let entry = self.pos_of[self.f.entry.0 as usize];
        self.do_tree(entry)?;
        self.c.unreachable().end();
        let extra = self.n_locals + 1 - self.n_params;
        let mut out = Vec::new();
        // `extra - 1` words, then two `i32`s.
        uleb(&mut out, 2);
        uleb(&mut out, u64::from(extra - 1));
        out.push(enc::I64);
        uleb(&mut out, 2);
        out.push(enc::I32);
        out.extend_from_slice(&self.c.b);
        Ok(out)
    }

    fn merge_children(&self, x: usize) -> Vec<usize> {
        let mut ys: Vec<usize> = self.cfg.children[x].iter().copied().filter(|&c| self.cfg.merge[c]).collect();
        ys.sort_by_key(|&y| std::cmp::Reverse(self.cfg.rpo[y]));
        ys
    }

    fn do_tree(&mut self, x: usize) -> Result<(), String> {
        let ys = self.merge_children(x);
        if self.cfg.loop_header[x] {
            self.c.loop_();
            self.ctx.push(Frame::Loop(x));
            self.node_within(x, &ys)?;
            self.ctx.pop();
            self.c.end();
        } else {
            self.node_within(x, &ys)?;
        }
        Ok(())
    }

    fn node_within(&mut self, x: usize, ys: &[usize]) -> Result<(), String> {
        if let Some((&y0, rest)) = ys.split_first() {
            self.c.block();
            self.ctx.push(Frame::BlockBefore(y0));
            self.node_within(x, rest)?;
            self.ctx.pop();
            self.c.end();
            return self.do_tree(y0);
        }
        let f = self.f;
        let blk = &f.blocks[x];
        for inst in &blk.insts {
            self.inst(inst)?;
        }
        match blk.term.as_ref().ok_or("a block with no terminator")? {
            Terminator::Jump { dest } => self.branch(x, *dest),
            Terminator::Br { cond, taken, not_taken } => match self.known.get(cond) {
                Some(&k) => self.branch(x, if k != 0 { *taken } else { *not_taken }),
                None => {
                    self.get(*cond);
                    self.c.i64_eqz().i32_eqz().if_();
                    self.ctx.push(Frame::If);
                    self.branch(x, *taken)?;
                    self.c.else_();
                    self.branch(x, *not_taken)?;
                    self.ctx.pop();
                    self.c.end();
                    Ok(())
                }
            },
            Terminator::Return { lo, .. } => {
                if let Some(cost) = self.cost {
                    let d = self.env.depth;
                    self.c.global_get(d).i32_const(cost).i32_add().global_set(d);
                }
                if let Some(bytes) = self.roots.as_ref().map(Slots::bytes) {
                    let sp = self.env.sp;
                    self.c.global_get(sp).i32_const(bytes as i32).i32_add().global_set(sp);
                }
                match lo {
                    Some(v) => self.get(*v),
                    None => {
                        self.c.i64_const(0);
                    }
                }
                self.c.ret();
                Ok(())
            }
            other => Err(format!("{other:?} is not a runtime body's")),
        }
    }

    fn branch(&mut self, from: usize, to: BlockId) -> Result<(), String> {
        let to = self.pos_of[to.0 as usize];
        let from_id = self.f.blocks[from].id;
        let mut moves = Vec::new();
        for i in &self.f.blocks[to].insts {
            if let MirInst::Phi { dest, args, .. } = i {
                let (_, v) = args.iter().find(|(b, _)| *b == from_id).ok_or("a phi that names no predecessor")?;
                moves.push((*dest, *v));
            }
        }
        for (k, (_, v)) in moves.iter().enumerate() {
            self.get(*v);
            self.c.local_set(self.phi_tmp[k]);
        }
        for (k, (dst, _)) in moves.iter().enumerate() {
            self.c.local_get(self.phi_tmp[k]);
            self.set(*dst);
        }
        let back = self.cfg.rpo[to] <= self.cfg.rpo[from];
        if back || self.cfg.merge[to] {
            let want = if back { Frame::Loop(to) } else { Frame::BlockBefore(to) };
            let depth = self.ctx.iter().rev().position(|&fr| fr == want).ok_or("a branch with no enclosing label")?;
            self.c.br(depth as u32);
            Ok(())
        } else {
            self.do_tree(to)
        }
    }

    /// A load (`op`, `align` as a power of two) or store at the word on
    /// the stack.
    fn mem(&mut self, op: u8, align: u32) {
        self.c.raw(op);
        uleb(&mut self.c.b, u64::from(align));
        uleb(&mut self.c.b, 0);
    }

    fn addr(&mut self, v: ValueId) {
        self.get(v);
        self.c.raw(enc::I32_WRAP_I64);
    }

    fn inst(&mut self, inst: &MirInst) -> Result<(), String> {
        let f = self.f;
        match inst {
            MirInst::Phi { .. } | MirInst::Probe { .. } => {}
            MirInst::Const { dest, c } => {
                let k = match *c {
                    MirConst::I64(k) => k,
                    MirConst::Bool(b) => i64::from(b),
                    MirConst::F64(x) => x as i64,
                };
                self.c.i64_const(k);
                self.set(*dest);
            }
            MirInst::Bin { dest, op, ty: MirTy::I64 | MirTy::Bool, lhs, rhs } => {
                let code = match op {
                    MirBinOp::BitAnd => enc::I64_AND,
                    MirBinOp::BitOr => enc::I64_OR,
                    MirBinOp::Xor => enc::I64_XOR,
                    MirBinOp::Shl => enc::I64_SHL,
                    MirBinOp::Shr => I64_SHR_S,
                    other => return Err(format!("`{}` may trap", other.as_str(MirTy::I64))),
                };
                self.get(*lhs);
                self.get(*rhs);
                self.c.raw(code);
                self.set(*dest);
            }
            MirInst::Unary { dest, op: MirUnaryOp::Neg, src } => {
                self.c.i64_const(0);
                self.get(*src);
                self.c.raw(enc::I64_SUB);
                self.set(*dest);
            }
            MirInst::Unary { dest, op: MirUnaryOp::Not, src } => {
                self.get(*src);
                self.c.i64_const(1).raw(enc::I64_XOR);
                self.set(*dest);
            }
            MirInst::Cmp { dest, op, ty, lhs, rhs } if !ty.is_float() => {
                let code = match op {
                    MirCmpOp::Lt => enc::I64_LT_S,
                    MirCmpOp::Le => enc::I64_LE_S,
                    MirCmpOp::Gt => enc::I64_GT_S,
                    MirCmpOp::Ge => enc::I64_GE_S,
                    MirCmpOp::Eq => enc::I64_EQ,
                    MirCmpOp::Ne => enc::I64_NE,
                    MirCmpOp::ULt => enc::I64_LT_U,
                    MirCmpOp::ULe => enc::I64_LE_U,
                    MirCmpOp::UGt => enc::I64_GT_U,
                    MirCmpOp::UGe => enc::I64_GE_U,
                };
                self.get(*lhs);
                self.get(*rhs);
                self.c.raw(code).raw(enc::I64_EXTEND_I32_U);
                self.set(*dest);
            }
            MirInst::HostInvoke { dest, dest_hi: None, native_id, args, layout } => {
                self.host(*dest, *native_id, *layout, args)?;
            }
            MirInst::Call { dest, dest_hi: None, target, args, .. } => {
                let i = *self.env.rt_label.get(target).ok_or("a call outside the runtime")?;
                for a in args {
                    self.get(*a);
                }
                self.c.call(self.env.rt_func[&i]);
                self.set(*dest);
            }
            MirInst::ExternCall { dest, sig, args } => self.extern_call(*dest, sig, &args[3.min(args.len())..])?,
            MirInst::LoadStatic { dest, .. } => {
                self.c.i64_const(0);
                self.set(*dest);
            }
            // Every word is an `i64`, as in program bodies (`emit.rs`).
            MirInst::Select { dest, cond, then, els, .. } => {
                self.get(*then);
                self.get(*els);
                self.get(*cond);
                self.c.raw(enc::I32_WRAP_I64).raw(enc::SELECT);
                self.set(*dest);
            }
            other => return Err(format!("{other:?} is not a runtime body's")),
        }
        let _ = f;
        Ok(())
    }

    fn host(&mut self, dest: ValueId, id: u16, layout: u8, args: &[ValueId]) -> Result<(), String> {
        use common as c;
        let unit = |this: &mut Self| {
            this.c.i64_const(0);
        };
        match id {
            c::MEM_HEAP_ID => {
                self.cx();
                self.c.i64_load(common::rt_layout::NATIVE_CTX_HEAP as u32);
            }
            c::MEM_SHARES_ID => unit(self),
            c::MEM_CYCLIC_ID => {
                let on = i64::from(self.env.cycles);
                self.known.insert(dest, on);
                self.c.i64_const(on);
            }
            c::MEM_LOAD8_ID => {
                self.addr(args[0]);
                self.mem(I64_LOAD8_U, 0);
            }
            c::MEM_LOAD16_ID => {
                self.addr(args[0]);
                self.mem(I64_LOAD16_U, 1);
            }
            c::MEM_LOAD32_ID => {
                self.addr(args[0]);
                self.mem(I64_LOAD32_U, 2);
            }
            c::MEM_LOAD64_ID => {
                self.addr(args[0]);
                self.mem(I64_LOAD, 3);
            }
            c::MEM_STORE8_ID | c::MEM_STORE16_ID | c::MEM_STORE32_ID | c::MEM_STORE64_ID => {
                self.addr(args[0]);
                self.get(args[1]);
                match id {
                    c::MEM_STORE8_ID => self.mem(I64_STORE8, 0),
                    c::MEM_STORE16_ID => self.mem(I64_STORE16, 1),
                    c::MEM_STORE32_ID => self.mem(I64_STORE32, 2),
                    _ => self.mem(I64_STORE, 3),
                }
                unit(self);
            }
            c::NUM_WRAPPING_ADD_ID | c::NUM_WRAPPING_SUB_ID | c::NUM_WRAPPING_MUL_ID => {
                self.get(args[0]);
                self.get(args[1]);
                self.c.raw(match id {
                    c::NUM_WRAPPING_ADD_ID => enc::I64_ADD,
                    c::NUM_WRAPPING_SUB_ID => enc::I64_SUB,
                    _ => enc::I64_MUL,
                });
            }
            c::NUM_WRAPPING_NEG_ID => {
                self.c.i64_const(0);
                self.get(args[0]);
                self.c.raw(enc::I64_SUB);
            }
            c::NUM_MUL_FITS_ID => {
                let (a, b) = (self.l(args[0]), self.l(args[1]));
                self.c.mul_fits(a, b);
            }
            c::MEM_COUNTERS_ID | c::MEM_BUMPS_ID => {
                let at = if id == c::MEM_COUNTERS_ID { common::rt_layout::NATIVE_CTX_ALLOC_COUNTS } else { common::rt_layout::NATIVE_CTX_ALLOC_BUMPS };
                self.cx();
                self.c.i64_load(at as u32);
            }
            c::MEM_LAYOUT_ID => {
                let k = *self.known.get(&args[0]).ok_or("`mem::raw::layout` of a value that is not a constant")?;
                let x = common::rt_layout::layout_value(k);
                self.known.insert(dest, x);
                self.c.i64_const(x);
            }
            c::MEM_COUNT_SHARED_ID | c::MEM_RELEASE_WORD_ID => {
                let rc = *self.env.runtime_idx.get("coil_rt::rc").ok_or("no `coil_rt::rc`")?;
                let f = *self.env.rt_func.get(&rc).ok_or("`coil_rt::rc` is not reached")?;
                self.c.local_get(0);
                self.get(args[0]);
                if id == c::MEM_COUNT_SHARED_ID {
                    self.get(args[1]);
                } else {
                    match self.known.get(&args[1]) {
                        Some(1) => {
                            self.c.i64_const(3);
                        }
                        Some(_) => {
                            self.c.i64_const(1);
                        }
                        None => {
                            self.get(args[1]);
                            self.c.i64_const(1).raw(enc::I64_SHL).i64_const(1).raw(enc::I64_OR);
                        }
                    }
                }
                self.c.call(f).drop_();
                unit(self);
            }
            c::MEM_CAS64_ID if self.env.threads.is_some() => {
                self.addr(args[0]);
                self.get(args[1]);
                self.get(args[2]);
                self.c.atomic(enc::ATOMIC_CAS64, 3);
            }
            c::MEM_FETCH_ADD64_ID if self.env.threads.is_some() => {
                self.addr(args[0]);
                self.get(args[1]);
                self.c.atomic(enc::ATOMIC_ADD64, 3);
            }
            c::MEM_CAS64_ID => {
                // One thread: load, compare, store.
                self.addr(args[0]);
                self.mem(I64_LOAD, 3);
                self.c.local_tee(self.t0);
                self.get(args[1]);
                self.c.raw(enc::I64_EQ).if_();
                self.addr(args[0]);
                self.get(args[2]);
                self.mem(I64_STORE, 3);
                self.c.end();
                self.c.local_get(self.t0);
            }
            c::MEM_FETCH_ADD64_ID => {
                self.addr(args[0]);
                self.mem(I64_LOAD, 3);
                self.c.local_set(self.t0);
                self.addr(args[0]);
                self.c.local_get(self.t0);
                self.get(args[1]);
                self.c.raw(enc::I64_ADD);
                self.mem(I64_STORE, 3);
                self.c.local_get(self.t0);
            }
            c::MEM_REGION_REFILL_ID | c::MEM_OS_MAP_ID..=c::MEM_OS_PAGE_SIZE_ID => {
                // The family's body, on the words in the shadow stack.
                let name = common::host_native_ids().find(|&(_, n)| n == usize::from(id)).map(|(n, _)| n).unwrap_or("?");
                let family = common::runtime_host_entry(name).and_then(|s| common::runtime_entries().find(|(e, _)| *e == s)).map(|(_, b)| b).ok_or("a host native of no family")?;
                let fi = *self.env.runtime_idx.get(family).ok_or("its family has no body")?;
                let func = *self.env.rt_func.get(&fi).ok_or("its family is not reached")?;
                let sp = self.env.sp;
                let bytes = (8 * args.len()).next_multiple_of(16) as i32;
                self.c.global_get(sp).i32_const(bytes).i32_sub().local_tee(self.u0).global_set(sp);
                for (k, a) in args.iter().enumerate() {
                    self.c.local_get(self.u0);
                    self.get(*a);
                    self.c.i64_store((8 * k) as u32);
                }
                self.c.local_get(0).i64_const(i64::from(id)).i64_const(i64::from(layout));
                self.c.local_get(self.u0).raw(enc::I64_EXTEND_I32_U).i64_const(args.len() as i64);
                self.c.call(func);
                self.c.global_get(sp).i32_const(bytes).i32_add().global_set(sp);
            }
            other => return Err(format!("host native {other} is not a runtime body's")),
        }
        self.set(dest);
        Ok(())
    }

    fn extern_call(&mut self, dest: ValueId, sig: &compiler::native_mir::MirExternSig, args: &[ValueId]) -> Result<(), String> {
        let sym = sig.symbol.as_str();
        let returns = common::decode_tag_operand(sig.ret).0 != common::tag::VOID;
        let a = self.env.addrs;
        let push_args = |this: &mut Self| {
            for v in args {
                this.get(*v);
            }
        };
        match extern_kind(&self.f.name, sym, self.env.runtime_idx, self.env.blocks) {
            Extern::Shim(i) => {
                push_args(self);
                let f = *self.env.rt_func.get(&i).ok_or("a shim that is not reached")?;
                self.c.call(f);
                if !returns {
                    self.c.drop_().i64_const(0);
                }
            }
            Extern::Wasi(i) => {
                let (_, params, errno) = WASI[i];
                if params.len() != args.len() {
                    return Err(format!("`{sym}` takes {} arguments", params.len()));
                }
                for (v, &t) in args.iter().zip(params) {
                    self.get(*v);
                    if t == enc::I32 {
                        self.c.raw(enc::I32_WRAP_I64);
                    }
                }
                self.c.call(self.env.wasi[i]);
                if errno {
                    self.c.raw(I64_EXTEND_I32_S);
                } else {
                    self.c.i64_const(0);
                }
            }
            Extern::Code(name) => {
                let i = self.env.runtime_idx[format!("coil_rt::{name}").as_str()];
                self.c.i64_const(i64::from(self.env.code_index[&i]));
            }
            Extern::Missing => return Err(format!("C function `{sym}`")),
            Extern::Own => match sym {
                "coil_rt_global" => {
                    self.c.i64_const(i64::from(a.global));
                }
                "coil_rt_environ" => {
                    self.c.i64_const(i64::from(a.environ));
                }
                "coil_rt_exports" => {
                    self.c.i64_const(i64::from(a.exports));
                }
                "coil_rt_messages" => {
                    self.c.i64_const(i64::from(a.messages));
                }
                "coil_wasm_state" if self.env.threads.is_some() => {
                    self.c.global_get(self.env.own_state).raw(enc::I64_EXTEND_I32_U);
                }
                "coil_wasm_wait" => {
                    let ops = self.env.threads.ok_or("a sleep in a module without threads")?;
                    self.addr(args[0]);
                    self.addr(args[1]);
                    self.get(args[2]);
                    match ops.wait {
                        Some(f) => self.c.call(f),
                        None => self.c.atomic(enc::ATOMIC_WAIT32, 2),
                    };
                    self.c.raw(enc::I64_EXTEND_I32_U);
                }
                "coil_wasm_notify" => {
                    let ops = self.env.threads.ok_or("a wake in a module without threads")?;
                    self.addr(args[0]);
                    self.addr(args[1]);
                    match ops.notify {
                        Some(f) => self.c.call(f),
                        None => self.c.atomic(enc::ATOMIC_NOTIFY, 2),
                    };
                    self.c.raw(enc::I64_EXTEND_I32_U);
                }
                "coil_wasm_spawn" => {
                    // 0 when it started: WASI's gives its number, or less
                    // than 0.
                    let ops = self.env.threads.ok_or("a thread in a module without threads")?;
                    if let Some(slot) = self.env.thread_slot {
                        self.c.i32_const(slot as i32);
                    }
                    self.addr(args[0]);
                    self.c.call(ops.spawn).i32_const(0).raw(enc::I32_LT_S).raw(enc::I64_EXTEND_I32_U);
                }
                "coil_wasm_state" | "coil_wasm_shared" => {
                    self.c.i64_const(i64::from(a.state));
                }
                "coil_wasm_pages" => {
                    self.c.memory_size().raw(enc::I64_EXTEND_I32_U);
                }
                "coil_wasm_grow" => {
                    self.get(args[0]);
                    self.c.raw(enc::I32_WRAP_I64).raw(0x40).raw(0).raw(I64_EXTEND_I32_S);
                }
                "coil_wasm_copy" => {
                    self.addr(args[0]);
                    self.addr(args[1]);
                    self.addr(args[2]);
                    self.c.memory_copy();
                    self.c.i64_const(0);
                }
                "coil_wasm_fill" => {
                    self.addr(args[0]);
                    self.addr(args[1]);
                    self.addr(args[2]);
                    self.c.fc(11).raw(0);
                    self.c.i64_const(0);
                }
                "coil_wasm_park_at" => {
                    // The offset of the context's park field `k`, a constant.
                    let k = self.known.get(&args[0]).copied().ok_or("coil_wasm_park_at of a value not known")?;
                    let at = self.env.park.get(k as usize).ok_or("coil_wasm_park_at past the fields")?;
                    self.c.i64_const(i64::from(*at));
                }
                "coil_wasm_pow_tables" => {
                    self.c.i64_const(i64::from(a.pow));
                }
                "coil_wasm_sp" => {
                    self.c.global_get(self.env.sp).raw(enc::I64_EXTEND_I32_U);
                }
                "coil_wasm_trap" => {
                    self.c.unreachable();
                    self.c.i64_const(0);
                }
                "coil_rt_hash_bytes" => {
                    push_args(self);
                    self.c.call(self.env.hash_func);
                }
                "coil_rt_umulh" => {
                    push_args(self);
                    self.c.call(self.env.umulh_func);
                }
                s if s.starts_with("coil_rt_call") => {
                    let ty = self.types.words(args.len() - 1);
                    for v in &args[1..] {
                        self.get(*v);
                    }
                    self.addr(args[0]);
                    self.c.raw(0x11);
                    uleb(&mut self.c.b, u64::from(ty));
                    uleb(&mut self.c.b, 0);
                }
                _ => self.rt_op(sym, args)?,
            },
        }
        self.set(dest);
        Ok(())
    }

    /// Float math on words, and the integer operations a body may not
    /// spell (the caller rules their traps out).
    fn rt_op(&mut self, sym: &str, a: &[ValueId]) -> Result<(), String> {
        let fl = |this: &mut Self, v: ValueId| {
            this.get(v);
            this.c.raw(enc::F64_REINTERPRET_I64);
        };
        match sym {
            "coil_rt_sdiv" | "coil_rt_srem" | "coil_rt_udiv" | "coil_rt_urem" => {
                self.get(a[0]);
                self.get(a[1]);
                self.c.raw(match sym {
                    "coil_rt_sdiv" => I64_DIV_S,
                    "coil_rt_srem" => I64_REM_S,
                    "coil_rt_udiv" => I64_DIV_U,
                    _ => I64_REM_U,
                });
            }
            "coil_rt_fadd" | "coil_rt_fsub" | "coil_rt_fmul" | "coil_rt_fdiv" => {
                fl(self, a[0]);
                fl(self, a[1]);
                self.c.raw(match sym {
                    "coil_rt_fadd" => enc::F64_ADD,
                    "coil_rt_fsub" => enc::F64_SUB,
                    "coil_rt_fmul" => enc::F64_MUL,
                    _ => enc::F64_DIV,
                });
                self.c.raw(enc::I64_REINTERPRET_F64);
            }
            "coil_rt_fneg" => {
                fl(self, a[0]);
                self.c.raw(enc::F64_NEG).raw(enc::I64_REINTERPRET_F64);
            }
            "coil_rt_fcmp" => {
                // 2 when either is a NaN, else -1, 0 or 1.
                fl(self, a[0]);
                fl(self, a[0]);
                self.c.raw(enc::F64_NE);
                fl(self, a[1]);
                fl(self, a[1]);
                self.c.raw(enc::F64_NE).raw(enc::I32_OR).if_with(enc::I64);
                self.c.i64_const(2);
                self.c.else_();
                self.c.i64_const(-1).i64_const(1).i64_const(0);
                fl(self, a[0]);
                fl(self, a[1]);
                self.c.raw(enc::F64_GT).raw(enc::SELECT);
                fl(self, a[0]);
                fl(self, a[1]);
                self.c.raw(enc::F64_LT).raw(enc::SELECT);
                self.c.end();
            }
            "coil_rt_i2f" => {
                self.get(a[0]);
                self.c.raw(enc::F64_CONVERT_I64_S).raw(enc::I64_REINTERPRET_F64);
            }
            "coil_rt_f2i" => {
                fl(self, a[0]);
                self.c.fc(enc::TRUNC_SAT_F64_S_I64);
            }
            "coil_rt_round32" => {
                fl(self, a[0]);
                self.c.raw(enc::F32_DEMOTE_F64).raw(enc::F64_PROMOTE_F32).raw(enc::I64_REINTERPRET_F64);
            }
            "coil_rt_widen32" => {
                self.get(a[0]);
                self.c.raw(enc::I32_WRAP_I64).raw(F32_REINTERPRET_I32).raw(enc::F64_PROMOTE_F32).raw(enc::I64_REINTERPRET_F64);
            }
            "coil_rt_narrow32" => {
                fl(self, a[0]);
                self.c.raw(enc::F32_DEMOTE_F64).raw(I32_REINTERPRET_F32).raw(enc::I64_EXTEND_I32_U);
            }
            other => return Err(format!("`{other}` is not an operation of this module")),
        }
        Ok(())
    }
}

const I64_LOAD: u8 = 0x29;
const I64_LOAD8_U: u8 = 0x31;
const I64_LOAD16_U: u8 = 0x33;
const I64_LOAD32_U: u8 = 0x35;
const I64_STORE: u8 = 0x37;
const I64_STORE8: u8 = 0x3c;
const I64_STORE16: u8 = 0x3d;
const I64_STORE32: u8 = 0x3e;
const I64_SHR_S: u8 = 0x87;
const I64_DIV_S: u8 = 0x7f;
const I64_DIV_U: u8 = 0x80;
const I64_REM_S: u8 = 0x81;
const I64_REM_U: u8 = 0x82;
const I64_EXTEND_I32_S: u8 = 0xac;
const I32_REINTERPRET_F32: u8 = 0xbc;
const F32_REINTERPRET_I32: u8 = 0xbe;

/// `hash_bytes(p, n, seed)`: `common::hash_seed::hash_bytes`, as
/// `coil_rt_hash_bytes` (and native code's inline string hash) computes it.
fn hash_bytes_body(fold_mul: u32) -> Vec<u8> {
    use common::hash_seed::{COMBINE_K, MIX_K};
    let (p, n, seed, key, a, i, tail, q) = (0, 1, 2, 3, 4, 5, 6, 7);
    let mut c = Code::default();
    c.local_get(seed).i64_const(32).raw(enc::I64_ROTL).i64_const(COMBINE_K as i64).raw(enc::I64_XOR).local_set(key);
    c.local_get(seed).i64_const(MIX_K as i64).raw(enc::I64_XOR).local_get(n).raw(enc::I64_XOR).local_set(a);
    c.local_get(p).raw(enc::I32_WRAP_I64).local_set(q);
    c.i64_const(0).local_set(i);
    c.block().loop_();
    c.local_get(i).i64_const(8).raw(enc::I64_ADD).local_get(n).raw(enc::I64_GE_U).br_if(1);
    c.local_get(a).local_get(q).local_get(i).raw(enc::I32_WRAP_I64).i32_add().i64_load_unaligned(0).raw(enc::I64_XOR).local_get(key).call(fold_mul).local_set(a);
    c.local_get(i).i64_const(8).raw(enc::I64_ADD).local_set(i).br(0);
    c.end().end();
    let end = |c: &mut Code, back: i32| {
        c.local_get(q).local_get(n).raw(enc::I32_WRAP_I64).i32_add().i32_const(back).i32_sub();
    };
    c.i64_const(0).local_set(tail);
    c.local_get(n).i64_const(8).raw(enc::I64_GE_U).if_();
    end(&mut c, 8);
    c.i64_load_unaligned(0).local_set(tail);
    c.else_().local_get(n).i64_const(4).raw(enc::I64_GE_U).if_();
    c.local_get(q).i64_load32_u(0);
    end(&mut c, 4);
    c.i64_load32_u(0).i64_const(32).raw(enc::I64_SHL).raw(enc::I64_OR).local_set(tail);
    c.else_().local_get(n).i64_eqz().i32_eqz().if_();
    c.local_get(q).i64_load8_u(0);
    c.local_get(q).local_get(n).i64_const(1).raw(enc::I64_SHR_U).raw(enc::I32_WRAP_I64).i32_add().i64_load8_u(0).i64_const(8).raw(enc::I64_SHL).raw(enc::I64_OR);
    end(&mut c, 1);
    c.i64_load8_u(0).i64_const(16).raw(enc::I64_SHL).raw(enc::I64_OR).local_set(tail);
    c.end().end().end();
    c.local_get(a).local_get(tail).raw(enc::I64_XOR).local_get(key).call(fold_mul).i64_const(0xFFFF_FFFF).raw(enc::I64_AND).end();
    let mut out = vec![2, 4, enc::I64, 1, enc::I32];
    out.extend_from_slice(&c.b);
    out
}

/// `umulh(a, b)`: the high word of the 128-bit product of unsigned `a` and
/// `b`.
fn umulh_body() -> Vec<u8> {
    const M: i64 = 0xFFFF_FFFF;
    let (a, b, a0, a1, b0, b1, p01, p10) = (0, 1, 2, 3, 4, 5, 6, 7);
    let mut c = Code::default();
    c.local_get(a).i64_const(M).raw(enc::I64_AND).local_set(a0);
    c.local_get(a).i64_const(32).raw(enc::I64_SHR_U).local_set(a1);
    c.local_get(b).i64_const(M).raw(enc::I64_AND).local_set(b0);
    c.local_get(b).i64_const(32).raw(enc::I64_SHR_U).local_set(b1);
    c.local_get(a0).local_get(b1).raw(enc::I64_MUL).local_set(p01);
    c.local_get(a1).local_get(b0).raw(enc::I64_MUL).local_set(p10);
    c.local_get(a0).local_get(b0).raw(enc::I64_MUL).i64_const(32).raw(enc::I64_SHR_U);
    c.local_get(p01).i64_const(M).raw(enc::I64_AND).raw(enc::I64_ADD);
    c.local_get(p10).i64_const(M).raw(enc::I64_AND).raw(enc::I64_ADD).local_set(a0);
    c.local_get(a1).local_get(b1).raw(enc::I64_MUL);
    c.local_get(p01).i64_const(32).raw(enc::I64_SHR_U).raw(enc::I64_ADD);
    c.local_get(p10).i64_const(32).raw(enc::I64_SHR_U).raw(enc::I64_ADD);
    c.local_get(a0).i64_const(32).raw(enc::I64_SHR_U).raw(enc::I64_ADD).end();
    let mut out = vec![1, 6, enc::I64];
    out.extend_from_slice(&c.b);
    out
}

/// The module: WASI imports, functions, the table, memory, the stack
/// pointer and budget, `memory` and `names` exported, the entries, the code
/// and the data. With threads (`threads`: the start function, which copies
/// the data in, and the type of WASI's `thread-spawn`) the memory is shared:
/// the host gives it to each instance, and each has its own of the globals,
/// the last its thread's state.
#[allow(clippy::too_many_arguments)]
fn assemble(types: &Types, wasi_types: &[u32], funcs: &[(u32, Vec<u8>)], elems: &[u32], pages: u64, d: &Data, names: &[(String, u32)], threads: Option<(u32, u32)>, stack: Stack) -> Vec<u8> {
    let name = |b: &mut Vec<u8>, s: &str| {
        uleb(b, s.len() as u64);
        b.extend_from_slice(s.as_bytes());
    };
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    let mut b = Vec::new();
    uleb(&mut b, types.list.len() as u64);
    for t in &types.list {
        b.push(0x60);
        uleb(&mut b, t.params.len() as u64);
        b.extend_from_slice(&t.params);
        uleb(&mut b, t.results.len() as u64);
        b.extend_from_slice(&t.results);
    }
    enc::section(&mut out, 1, &b);
    let mut b = Vec::new();
    uleb(&mut b, WASI.len() as u64 + if threads.is_some() { 2 } else { 0 });
    for (&(n, ..), &t) in WASI.iter().zip(wasi_types) {
        name(&mut b, "wasi_snapshot_preview1");
        name(&mut b, n);
        b.push(0x00);
        uleb(&mut b, u64::from(t));
    }
    if let Some((_, spawn)) = threads {
        name(&mut b, "wasi");
        name(&mut b, "thread-spawn");
        b.push(0x00);
        uleb(&mut b, u64::from(spawn));
        name(&mut b, "env");
        name(&mut b, "memory");
        // Shared, with the most wasm32 has as its limit.
        b.extend_from_slice(&[0x02, 0x03]);
        uleb(&mut b, pages);
        uleb(&mut b, 65536);
    }
    enc::section(&mut out, 2, &b);
    let mut b = Vec::new();
    uleb(&mut b, funcs.len() as u64);
    for (t, _) in funcs {
        uleb(&mut b, u64::from(*t));
    }
    enc::section(&mut out, 3, &b);
    // The table: index 0 is no function.
    let mut b = vec![1, 0x70, 0x00];
    uleb(&mut b, elems.len() as u64 + 1);
    enc::section(&mut out, 4, &b);
    if threads.is_none() {
        let mut b = vec![1, 0x00];
        uleb(&mut b, pages);
        enc::section(&mut out, 5, &b);
    }
    let mut b = vec![if threads.is_some() { 3 } else { 2 }, enc::I32, 1, 0x41];
    enc::sleb(&mut b, i64::from(stack.top));
    b.extend_from_slice(&[0x0b, enc::I32, 1, 0x41]);
    enc::sleb(&mut b, i64::from(stack.budget));
    b.push(0x0b);
    if threads.is_some() {
        b.extend_from_slice(&[enc::I32, 1, 0x41, 0x00, 0x0b]);
    }
    enc::section(&mut out, 6, &b);
    let mut b = Vec::new();
    uleb(&mut b, 1 + names.len() as u64);
    name(&mut b, "memory");
    b.extend_from_slice(&[0x02, 0x00]);
    for (n, f) in names {
        name(&mut b, n);
        b.push(0x00);
        uleb(&mut b, u64::from(*f));
    }
    enc::section(&mut out, 7, &b);
    if let Some((init, _)) = threads {
        let mut b = Vec::new();
        uleb(&mut b, u64::from(init));
        enc::section(&mut out, 8, &b);
    }
    let mut b = vec![1, 0x00, 0x41, 0x01, 0x0b];
    uleb(&mut b, elems.len() as u64);
    for &f in elems {
        uleb(&mut b, u64::from(f));
    }
    enc::section(&mut out, 9, &b);
    let runs = d.runs();
    if threads.is_some() {
        // The code names the segments: their count comes first.
        let mut b = Vec::new();
        uleb(&mut b, runs.len() as u64);
        enc::section(&mut out, 12, &b);
    }
    let mut b = Vec::new();
    uleb(&mut b, funcs.len() as u64);
    for (_, code) in funcs {
        uleb(&mut b, code.len() as u64);
        b.extend_from_slice(code);
    }
    enc::section(&mut out, 10, &b);
    let mut b = Vec::new();
    uleb(&mut b, runs.len() as u64);
    for &(start, end) in &runs {
        if threads.is_some() {
            b.push(0x01);
        } else {
            b.extend_from_slice(&[0x00, 0x41]);
            enc::sleb(&mut b, i64::from(d.base) + start as i64);
            b.push(0x0b);
        }
        uleb(&mut b, (end - start) as u64);
        b.extend_from_slice(&d.bytes[start..end]);
    }
    enc::section(&mut out, 11, &b);
    out
}

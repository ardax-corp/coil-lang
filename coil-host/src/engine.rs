//! A program as a WebAssembly module with Coil's runtime in it, run in this
//! process (`docs/internals/wasm-interp.md`): `coil test --engine wasm`, and
//! all that `coil` built for wasm runs. The module is the one `coil package
//! --target wasm32-wasip1` writes, so what WASI lacks (sockets, processes,
//! C libraries, threads) such a program lacks too.
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[cfg(target_family = "wasm")]
mod page;

use coil_wasm::coil_rt::{self, Input, STATE_MOST, Stack, Test};
use coil_wasm_interp::{Instance, Module, Trap, Wasi, Watch};
use common::ArchivedProgram;

/// The triple a program for the engine is compiled for: its `target::os()`
/// is `wasi`.
pub const TRIPLE: &str = "wasm32-wasip1";

/// The largest region of the program's heap: address space, of which it
/// uses what it needs. A module's memory is all there.
const REGION: u64 = if cfg!(target_family = "wasm") {
    128 << 20
} else if cfg!(windows) {
    256 << 20
} else {
    1 << 30
};

/// What there is room for besides it before the memory moves.
const REST: u64 = if cfg!(target_family = "wasm") { 24 << 20 } else { 384 << 20 };

/// Native code runs on a stack of 256 MiB, for deep recursions, and so
/// does the module where memory it does not use costs nothing. A module a
/// page runs is on the stack of its worker, about 1 MiB.
fn stack() -> Stack {
    #[cfg(target_family = "wasm")]
    if page::there() {
        return Stack { budget: 384 << 10, top: 1 << 20 };
    }
    if cfg!(unix) {
        Stack { budget: 192 << 20, top: 256 << 20 }
    } else if cfg!(windows) {
        Stack { budget: 48 << 20, top: 64 << 20 }
    } else {
        Stack { budget: 8 << 20, top: 16 << 20 }
    }
}
/// The words of the engine's stack: a frame's cost to the budget is a byte
/// for each byte of its words, and some.
const WORDS: usize = if cfg!(unix) {
    32 << 20
} else if cfg!(windows) {
    8 << 20
} else {
    2 << 20
};

/// The calls and loop rounds between two looks at the clock.
const SLICE: u64 = 1 << 20;

/// A compiled program.
pub struct Program {
    /// The module, as a WASI host takes it.
    pub bytes: Vec<u8>,
    state: u32,
    test: Test,
}

/// `COIL_RT_COUNT_CHECK=1` (set in the rc-check cells): the runtime checks
/// the counts at the program's end (`COUNT_CHECK` in `rt.coil`).
/// `COIL_RC_LEAKS=1`: it reports what they left (`LEAK_CHECK`).
/// Whether either is on.
pub fn end_checks() -> bool {
    let on = |name: &str| std::env::var_os(name).is_some_and(|v| v == "1");
    let (counts, leaks) = (on("COIL_RT_COUNT_CHECK"), on("COIL_RC_LEAKS"));
    compiler::macros::set_rt_count_check(counts);
    compiler::macros::set_rt_leak_check(leaks);
    counts || leaks
}

/// Compile `program`, an archive with its MIR. `Err`: what it needs that a
/// module cannot have.
pub fn compile(program: &ArchivedProgram) -> Result<Program, String> {
    let checks = end_checks();
    let memory = common::MemoryStrategy::from_code(program.memory).ok_or("the program's memory strategy is not known")?;
    let (mut bodies, mut pcs) = compiler::native_mir::archive::decode_executable(&program.native_mir, memory)?;
    let start = coil_runtime::start_body(&bodies, &pcs, &program.startup, program.main)?;
    let cases = coil_runtime::case_starts(&bodies, &pcs, &program.startup)?;
    let mut debug = program.debug_bundle();
    let first = pcs.values().max().map_or(0, |&m| m + 1);
    for (b, id) in std::iter::once(start).chain(cases).zip(first..) {
        pcs.insert(b.name.clone(), id);
        // Past every other body: the symbols stay sorted by id.
        debug.fn_symbols.push(common::FnDebugSym { name: b.name.clone(), body_id: id });
        bodies.push(b);
    }
    let label = bodies.iter().filter_map(|b| b.entry).map(|l| l.0 + 1).max().unwrap_or(0);
    let hooks: Vec<&str> = program.strategy_hooks.iter().map(String::as_str).collect();
    let own;
    let runtime = if memory == common::MemoryStrategy::Counting && hooks.is_empty() && !checks {
        coil_runtime::inside()?
    } else {
        own = coil_runtime::bodies(coil_runtime::Target { triple: TRIPLE, facts: Some(TRIPLE) }, label, memory, &hooks, false)?;
        &own
    };
    let out = coil_rt::build(&Input {
        program: &bodies,
        pcs: &pcs,
        start: Some(common::NATIVE_START_NAME),
        static_slots: program.static_slot_count as usize,
        runtime,
        strings: &program.strings,
        constants: &program.constants,
        class_kinds: &program.class_word_kinds,
        options: program.memory_options,
        debug: &debug,
        custom_strategy: program.strategy_type.strip_prefix("mem::") != Some(memory.type_name()),
        memory,
        cycles: coil_runtime::may_cycle(&bodies),
        exports: &[],
        structs: &program.struct_layouts,
        c: None,
        threads: false,
        stack: stack(),
    })?;
    Ok(Program { bytes: out.module, state: out.state, test: out.test })
}

/// How a run ended.
pub struct Ended {
    pub status: i32,
    /// It ran past its limit, and was ended.
    pub timed_out: bool,
    /// Why it ended without a status of its own: a fault of the module's.
    pub fault: Option<String>,
    /// The hits of each coverage probe.
    pub hits: Vec<u32>,
}

/// What a program may print to: shared, so what it printed is there however
/// it ends.
#[derive(Clone, Default)]
pub struct Printed(Arc<Mutex<Vec<u8>>>);

impl Printed {
    pub fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Write for Printed {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A [`Program`] ready to run, any number of times.
pub struct Runner {
    /// The module where a page runs it itself ([`page`]).
    #[cfg(target_family = "wasm")]
    bytes: Vec<u8>,
    module: Arc<Module>,
    start: u32,
    state: u32,
    test: Test,
}

impl Runner {
    pub fn new(program: Program, timed: bool) -> Result<Self, String> {
        #[cfg(target_family = "wasm")]
        let bytes = if page::there() { program.bytes.clone() } else { Vec::new() };
        let mut module = Module::read(program.bytes)?;
        if timed {
            module.watch_all(Watch { counts: true, hook: None });
        }
        let start = module.export("_start").ok_or("the module has no start")?;
        Ok(Self {
            #[cfg(target_family = "wasm")]
            bytes,
            module: Arc::new(module),
            start,
            state: program.state,
            test: program.test,
        })
    }

    /// Run `main`, or the test case with the number `case`, with `args`
    /// (the program's name first) until it ends or `until` passes.
    pub fn run(&self, case: Option<usize>, args: Vec<String>, output: Option<(Printed, Printed)>, until: Option<Instant>) -> Result<Ended, String> {
        #[cfg(target_family = "wasm")]
        if let Some(ended) = page::run(&self.bytes, &self.test, case, &args, output.as_ref())? {
            return Ok(ended);
        }
        let mut wasi = Wasi::new(&self.module);
        wasi.args = args;
        wasi.env = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
        match output {
            Some((stdout, stderr)) => {
                wasi.stdout = Some(Box::new(stdout));
                wasi.stderr = Some(Box::new(stderr));
            }
            None => wasi.stdin = true,
        }
        let mut instance = Instance::with_stack(Arc::clone(&self.module), usize::try_from(REGION + REST).map_err(|e| e.to_string())?, WORDS)?;
        let at = (self.state + STATE_MOST) as usize;
        // The runtime asks for 64 KiB more, to align it.
        instance.memory[at..at + 8].copy_from_slice(&(REGION + (64 << 10)).to_le_bytes());
        if let Some(case) = case {
            let start = self.test.starts.get(&case).ok_or_else(|| format!("the module has no test case {case}"))?;
            instance.memory[self.test.start as usize..][..4].copy_from_slice(&start.to_le_bytes());
        }
        if let Some(until) = until {
            instance.until = Some((until, SLICE));
            instance.fuel = SLICE;
        }
        let ended = instance.call(&mut wasi, self.start, &[]);
        let hits = instance.memory[self.test.probes as usize..][..4 * self.test.probes_len].as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect();
        let (status, fault) = match ended {
            Ok(_) => (0, None),
            Err(Trap::Exit(status)) => (status, None),
            Err(Trap::Fuel) => return Ok(Ended { status: 1, timed_out: true, fault: None, hits }),
            Err(Trap::Host(why) | Trap::Invalid(why)) => (1, Some(why)),
            Err(trap) => (1, Some(format!("WebAssembly trap: {trap:?}"))),
        };
        Ok(Ended { status, timed_out: false, fault, hits })
    }
}

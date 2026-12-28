//! Compile-time code as a WebAssembly module with the runtime written in
//! Coil (`coil-wasm`'s `coil_rt::Inside`), and an instance of it that calls
//! its functions (`coil-wasm-interp`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use coil_wasm::coil_rt::{self, Inside, Input};
use coil_wasm_interp::{Instance, Module, Saved, Trap, Wasi, Watch};
use common::HeapSnapshot;
use compiler::ComptimeLimits;
use compiler::macros::CompiledExpansion;
use compiler::native_mir::NativeBody;

use crate::gate::{Gate, Hook, Printed};
use crate::snapshot::Source;
use crate::view::View;

/// A program made runnable, once for every thread.
pub struct Program {
    module: Arc<Module>,
    inside: Inside,
    /// The word kinds of the classes' fields, by [`common::type_kinds_index`].
    class_kinds: Vec<Vec<u8>>,
}

impl Program {
    /// `program`, kept in it. With `entries` only what those reach.
    pub fn of(program: &CompiledExpansion, entries: Option<&[u32]>) -> Result<Arc<Self>, String> {
        type Made = Result<Arc<Program>, String>;
        let made = program.runnable.get_or_init(|| Arc::new(Self::make(program, entries).map(Arc::new)) as Arc<_>);
        made.downcast_ref::<Made>().expect("this host made it").clone()
    }

    fn make(program: &CompiledExpansion, entries: Option<&[u32]>) -> Result<Self, String> {
        let pcs: HashMap<String, u32> = program.program_debug.fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
        let bodies: Vec<NativeBody> = match entries {
            None => program.mir.to_vec(),
            Some(entries) => {
                let named = program.mir.iter().enumerate().filter(|(_, b)| pcs.get(&b.name).is_some_and(|pc| entries.contains(pc)));
                let mut bodies = coil_runtime::reached(&program.mir, named.map(|(i, _)| i));
                bodies.retain(|b| !common::is_runtime_body(&b.name));
                bodies
            }
        };
        let built = coil_rt::build(&Input {
            program: &bodies,
            pcs: &pcs,
            start: None,
            static_slots: program.static_slot_count as usize,
            runtime: coil_runtime::inside()?,
            strings: &program.strings,
            constants: &program.constants,
            class_kinds: &program.class_word_kinds,
            options: common::MemoryOptions::default(),
            debug: &program.program_debug,
            custom_strategy: false,
            memory: common::MemoryStrategy::Counting,
            cycles: coil_runtime::may_cycle(&bodies),
            exports: &[],
            structs: &[],
            c: None,
            threads: false,
            stack: Default::default(),
        })?;
        let inside = built.inside.ok_or("the module has no functions to call")?;
        let mut module = Module::read(built.module)?;
        for f in &inside.program {
            module.watch(*f, Watch { counts: true, hook: None });
        }
        module.watch(inside.host, Watch { counts: false, hook: Some(Hook::Native as u32) });
        for (hook, body) in Hook::SOCKETS {
            if let Some(f) = inside.runtime.get(body) {
                module.watch(*f, Watch { counts: false, hook: Some(hook as u32) });
            }
        }
        let mut class_kinds = Vec::new();
        for class in &program.class_word_kinds {
            let at = common::type_kinds_index(class.type_id);
            class_kinds.resize(class_kinds.len().max(at + 1), Vec::new());
            class_kinds[at].clone_from(&class.kinds);
        }
        Ok(Self { module: Arc::new(module), inside, class_kinds })
    }
}

/// The region of an evaluator's heap: address space, of which it uses what
/// the evaluation needs. Windows counts it against what the system has, and
/// a `coil` built for wasm has 4 GiB of it for everything.
const REGION: u64 = if cfg!(target_family = "wasm") {
    128 << 20
} else if cfg!(windows) {
    256 << 20
} else {
    1 << 30
};

/// What there is room for besides it: strings, arrays and the runtime's
/// tables. Past it the memory moves as it grows.
const REST: u64 = if cfg!(target_family = "wasm") { 8 << 20 } else { 128 << 20 };

/// How a call failed.
pub enum Failure {
    /// It panicked: its message went to what it printed.
    Panicked,
    /// It stopped without a panic, and may have printed why.
    Aborted,
    Because(String),
}

/// An instance of a [`Program`], and its state before any call.
pub struct Evaluator {
    program: Arc<Program>,
    instance: Instance,
    pub gate: Gate,
    pub printed: Printed,
    base: Saved,
    /// The program's strings, objects outside the heap.
    literals: HashSet<u64>,
    /// The calls and loop rounds the last call took.
    pub steps: u64,
    /// The last call ran out of steps.
    pub over_budget: bool,
}

impl Evaluator {
    pub fn new(program: Arc<Program>) -> Result<Self, String> {
        let module = Arc::clone(&program.module);
        let mut wasi = Wasi::new(&module);
        wasi.env = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
        let printed = Printed::default();
        wasi.stdout = Some(Box::new(printed.clone()));
        wasi.stderr = Some(Box::new(printed.clone()));
        let mut instance = Instance::new(module, usize::try_from(REGION + REST).map_err(|e| e.to_string())?)?;
        let at = (program.inside.state + coil_rt::STATE_MOST) as usize;
        // The runtime asks for 64 KiB more, to align it.
        instance.memory[at..at + 8].copy_from_slice(&(REGION + (64 << 10)).to_le_bytes());
        let base = instance.save(0..0);
        let gate = Gate::new(wasi, program.inside.refused.clone());
        let mut out = Self { program, instance, gate, printed, base, literals: HashSet::new(), steps: 0, over_budget: false };
        let ctx = out.ctx();
        out.runtime("coil_rt::wasi_start", &[ctx]).map_err(|trap| format!("the runtime does not start: {trap:?} {}", out.printed.text()))?;
        out.base = out.instance.save(out.unused());
        let field = |which| out.view().u64(ctx + common::rt_layout::layout_value(which) as u64);
        let (table, n) = (field(common::memory_layout::CTX_STRING_CACHE), field(common::memory_layout::CTX_STRINGS_LEN));
        out.literals = out.view().words(table, n).into_iter().collect();
        Ok(out)
    }

    fn ctx(&self) -> u64 {
        self.program.inside.ctx.into()
    }

    pub fn view(&self) -> View<'_> {
        View(&self.instance.memory)
    }

    /// The part of the heap's region nothing was written to yet.
    fn unused(&self) -> std::ops::Range<usize> {
        let word = |at: usize| self.view().u64(u64::from(self.program.inside.rt) + at as u64) as usize;
        let len = self.instance.memory.len();
        let next = word(coil_runtime::layout::COIL_RT_NEXT).min(len);
        next..word(coil_runtime::layout::COIL_RT_HI).clamp(next, len)
    }

    /// Back to the state before any call, whatever happened since.
    pub fn restore(&mut self) {
        let unused = self.unused();
        self.instance.restore(&self.base, unused);
        self.gate.wasi.reset();
    }

    /// Call the runtime's `body`.
    fn runtime(&mut self, body: &str, args: &[u64]) -> Result<u64, Trap> {
        let f = self.program.inside.runtime.get(body).copied().ok_or_else(|| Trap::Host(format!("there is no `{body}`")))?;
        self.instance.fuel = u64::MAX;
        self.instance.call(&mut self.gate, f, args)
    }

    /// `bytes` in the instance's own memory.
    fn put(&mut self, bytes: &[u8]) -> Result<u64, Trap> {
        let p = self.runtime("coil_rt::wasi_malloc", &[bytes.len().max(1) as u64])?;
        let at = p as usize;
        self.instance.memory.get_mut(at..at + bytes.len()).filter(|_| p != 0).ok_or(Trap::Limit)?.copy_from_slice(bytes);
        Ok(p)
    }

    fn free(&mut self, p: u64) -> Result<(), Trap> {
        self.runtime("coil_rt::wasi_free", &[p]).map(|_| ())
    }

    /// A new string object, which the caller owns ([`Self::drop_word`]).
    pub fn string(&mut self, s: &str) -> Result<u64, Failure> {
        let make = |e: &mut Self| {
            let p = e.put(s.as_bytes())?;
            let o = e.runtime("coil_rt::new_string", &[e.ctx(), p, s.len() as u64])?;
            e.free(p)?;
            e.runtime("coil_rt::rc", &[e.ctx(), o, 0])?;
            Ok(o)
        };
        make(self).map_err(|_: Trap| Failure::Aborted)
    }

    /// Word `w` loses an owner.
    pub fn drop_word(&mut self, w: u64) {
        let _ = self.runtime("coil_rt::rc", &[self.ctx(), w, 1]);
    }

    /// Call `entry` within `limits`.
    pub fn call(&mut self, entry: u32, args: &[u64], limits: &ComptimeLimits) -> Result<u64, Failure> {
        (self.steps, self.over_budget) = (0, false);
        self.printed.clear();
        let Some(f) = self.program.inside.entries.get(&entry).copied() else {
            return Err(Failure::Because("it has no code".to_string()));
        };
        let words: Vec<u8> = args.iter().flat_map(|w| w.to_le_bytes()).collect();
        let ctx = self.ctx();
        let prepared = self.put(&words).and_then(|p| {
            self.runtime("coil_rt::em_set_heap_limit", &[ctx, limits.heap_bytes])?;
            Ok(p)
        });
        let Ok(p) = prepared else { return Err(Failure::Aborted) };
        self.instance.fuel = limits.steps;
        // The heap counts what it holds; this ends what outgrows it at once.
        let most = REGION.saturating_add(REST).saturating_add(limits.heap_bytes.saturating_mul(2));
        self.instance.max_bytes = usize::try_from(most).unwrap_or(usize::MAX);
        let out = self.instance.call(&mut self.gate, f, &[ctx, p]);
        self.steps = limits.steps - self.instance.fuel.min(limits.steps);
        let too_much = || {
            Failure::Because(format!(
                "it used too much memory: {} MiB of live objects is the limit; \
                 raise it with `--comptime-mem MIB`",
                limits.heap_bytes >> 20
            ))
        };
        match out {
            Ok(_) if self.view().u64(ctx + common::rt_layout::NATIVE_CTX_BAIL as u64) != 0 => {
                self.gate.stop_clock();
                // Its report, and the pads it left.
                let texts = self.program.inside.texts.into();
                let finish = self.program.inside.runtime.get("coil_rt::finish").copied();
                self.instance.fuel = limits.steps;
                let _ = finish.map(|f| self.instance.call(&mut self.gate, f, &[ctx, texts]));
                if self.printed.text().starts_with("panic: heap limit exceeded") { Err(too_much()) } else { Err(Failure::Panicked) }
            }
            Ok(word) => {
                let _ = self.free(p);
                Ok(word)
            }
            Err(Trap::Fuel) => {
                self.over_budget = true;
                Err(Failure::Because(format!(
                    "it ran too long: {} steps (loop iterations + calls) is the limit; \
                     is there an infinite loop? Raise it with `--comptime-steps N`",
                    limits.steps
                )))
            }
            Err(Trap::Limit) => Err(too_much()),
            Err(Trap::Host(why) | Trap::Invalid(why)) => Err(Failure::Because(why)),
            Err(Trap::Stack) => Err(Failure::Because("stack overflow: its calls are too deep".to_string())),
            Err(_) if self.printed.text().starts_with("out of memory") => Err(too_much()),
            Err(_) => Err(Failure::Aborted),
        }
    }

    /// The text of string word `w`, when it is one.
    pub fn text(&self, w: u64) -> Option<String> {
        self.view().string(w)
    }

    fn static_at(&self, slot: u32) -> usize {
        self.program.inside.statics as usize + 8 * slot as usize
    }

    pub fn static_word(&self, slot: u32) -> u64 {
        self.view().u64(self.static_at(slot) as u64)
    }

    pub fn set_static(&mut self, slot: u32, word: u64) {
        let at = self.static_at(slot);
        if let Some(to) = self.instance.memory.get_mut(at..at + 8) {
            to.copy_from_slice(&word.to_le_bytes());
        }
    }

    /// Rebuild `snapshot`'s values in their static slots.
    pub fn rebuild(&mut self, snapshot: &HeapSnapshot) -> Result<(), String> {
        let words: Vec<u8> = snapshot.encode().iter().flat_map(|w| w.to_le_bytes()).collect();
        let ctx = self.ctx();
        let made = self.put(&words).and_then(|p| {
            self.runtime("coil_rt::snap_restore_at", &[ctx, p])?;
            self.free(p)
        });
        made.map_err(|trap| format!("a computed value cannot be rebuilt: {trap:?}"))
    }

    /// After a call that failed: the values in its memory can be read again.
    pub fn settle(&mut self) {
        self.instance.restore_globals(&self.base);
    }
}

impl Source for Evaluator {
    fn view(&self) -> View<'_> {
        self.view()
    }

    fn object_of(&mut self, w: u64) -> u64 {
        match self.runtime("coil_rt::object_of", &[self.ctx(), w]) {
            Ok(0) | Err(_) if self.literals.contains(&(w & !1)) => w & !1,
            Ok(o) => o,
            Err(_) => 0,
        }
    }

    fn class_kinds(&self, type_id: u32) -> &[u8] {
        self.program.class_kinds.get(common::type_kinds_index(type_id)).map_or(&[], Vec::as_slice)
    }
}

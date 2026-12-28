//! Compile-time execution of user macros and consts.
//!
//! [`IsolateMacroHost`] implements [`compiler::macros::MacroHost`]: each
//! expansion entry runs with only pure host natives and the IO it was
//! granted ([`gate`]), a step budget and a heap cap ([`ComptimeLimits`],
//! `--comptime-steps` / `--comptime-mem`), so a macro cannot touch the
//! outside world, hang the build or exhaust its memory.
//!
//! A program's MIR is compiled to WebAssembly together with the runtime
//! written in Coil, and the module runs in the compiler on an engine of its
//! own ([`eval`]). What a run may reach is that module's memory.
//!
//! Each thread keeps one evaluator per expansion program (#1008). After a
//! call its memory goes back to what it was before the first one, so every
//! call starts as on a fresh one.

mod eval;
mod gate;
mod snapshot;
mod view;

use std::cell::RefCell;
use std::sync::Arc;

use compiler::ComptimeLimits;
use compiler::macros::{
    CompiledExpansion, ComptimeIo, ConstEval, ConstEvalError, ConstEvalOutcome, ConstRecord, FoldCall, FoldValue, MacroHost,
    MacroRun,
};

use eval::{Evaluator, Failure, Program};
use gate::Printed;
use snapshot::Root;

/// Runs macros and consts in a sandbox.
#[derive(Default)]
pub struct IsolateMacroHost;

impl IsolateMacroHost {
    pub fn shared() -> Arc<dyn MacroHost> {
        Arc::new(Self)
    }
}

/// Make every pipeline created after this call run user macros in a sandbox.
pub fn install() {
    compiler::macros::install_default_host(IsolateMacroHost::shared());
}

impl MacroHost for IsolateMacroHost {
    fn build_id(&self) -> &'static str {
        coil_build_id::BUILD_ID
    }

    fn runs_mir(&self) -> bool {
        true
    }

    fn run(
        &self,
        program: &CompiledExpansion,
        calls: &[(u32, String)],
        limits: &ComptimeLimits,
        io: &ComptimeIo,
    ) -> Vec<MacroRun> {
        let mut evaluator = match take_evaluator(program) {
            Ok(e) => e,
            Err(why) => return calls.iter().map(|_| (Err(why.clone()), Vec::new())).collect(),
        };
        let io = Arc::new(io.clone());
        let out = calls
            .iter()
            .map(|(entry, input)| {
                evaluator.gate.begin(Some(Arc::clone(&io)), true, limits.timeout_secs);
                let result = expand(&mut evaluator, *entry, input, limits);
                let (accesses, late) = evaluator.gate.end();
                evaluator.restore();
                (result.and_then(|text| late.map_or(Ok(text), Err)), accesses)
            })
            .collect();
        keep_evaluator(program, evaluator);
        out
    }

    fn eval_consts(
        &self,
        program: &CompiledExpansion,
        consts: &[ConstEval],
        folds: &[FoldCall],
        limits: &ComptimeLimits,
        io: &[ComptimeIo],
    ) -> Result<ConstEvalOutcome, ConstEvalError> {
        let entries: Vec<u32> = consts.iter().map(|c| c.entry).chain(folds.iter().map(|f| f.entry)).collect();
        let evaluator = Program::of(program, Some(&entries)).and_then(Evaluator::new);
        let io: Vec<Arc<ComptimeIo>> = io.iter().cloned().map(Arc::new).collect();
        match evaluator {
            Ok(evaluator) => Consts { evaluator, consts, limits, done: Vec::new(), skipped: Vec::new() }.eval(folds, &io),
            Err(reason) => match consts.iter().position(|c| !c.silent) {
                Some(index) => Err(ConstEvalError::Failed { index, reason }),
                None => Ok(ConstEvalOutcome {
                    skipped: (0..consts.len()).collect(),
                    folded: vec![None; folds.len()],
                    ..Default::default()
                }),
            },
        }
    }
}

/// The initializers of a module being computed, each value in its slot.
struct Consts<'a> {
    evaluator: Evaluator,
    consts: &'a [ConstEval],
    limits: &'a ComptimeLimits,
    /// Those computed, and those left to the program's startup.
    done: Vec<usize>,
    skipped: Vec<usize>,
}

impl Consts<'_> {
    /// Run each initializer and keep its value in its slot, then snapshot
    /// them all, then run the folds. A silent item or fold that fails leaves
    /// the evaluator in an unknown state, so the values computed so far are
    /// rebuilt in a fresh one from a snapshot.
    fn eval(mut self, folds: &[FoldCall], io: &[Arc<ComptimeIo>]) -> Result<ConstEvalOutcome, ConstEvalError> {
        let mut silent_left = ComptimeLimits::SILENT_MODULE_STEPS;
        let mut records = Vec::new();
        for (index, c) in self.consts.iter().enumerate() {
            let failed = |reason| ConstEvalError::Failed { index, reason };
            if let Some(snapshot) = &c.cached {
                self.evaluator.rebuild(snapshot).map_err(failed)?;
                self.done.push(index);
                continue;
            }
            let Some(limits) = self.item_limits(c.silent, silent_left) else {
                self.skipped.push(index);
                continue;
            };
            let e = &mut self.evaluator;
            let grants = if c.silent { None } else { io.get(c.io as usize).cloned() };
            e.gate.begin(grants, c.record, limits.timeout_secs);
            let mut outcome = e.call(c.entry, &[], &limits);
            let (accesses, late) = e.gate.end();
            if c.silent {
                silent_left = silent_left.saturating_sub(e.steps);
            } else if outcome.is_ok() && let Some(late) = late {
                // Past the clock, a result is an evaluation cut short.
                outcome = Err(Failure::Because(late));
            }
            match outcome {
                Ok(value) => {
                    e.set_static(c.slot, value);
                    self.done.push(index);
                    if !accesses.is_empty() {
                        let root = Root { slot: c.slot, value, kind: c.kind };
                        // A value with no snapshot form fails the whole capture below.
                        if let Ok(snapshot) = snapshot::capture(e, &[root]) {
                            records.push(ConstRecord { index, accesses, snapshot });
                        }
                    }
                }
                Err(_) if c.silent => {
                    self.skipped.push(index);
                    self.evaluator.settle();
                    let snapshot = self.capture()?;
                    self.evaluator.restore();
                    self.evaluator.rebuild(&snapshot).map_err(failed)?;
                }
                Err(why) => return Err(failed(reason(why, &e.printed))),
            }
        }
        let snapshot = self.capture()?;
        self.skipped.sort_unstable();
        let mut folded = Vec::with_capacity(folds.len());
        let mut over_budget = Vec::new();
        for (index, f) in folds.iter().enumerate() {
            let Some(limits) = self.item_limits(true, silent_left) else {
                folded.push(None);
                continue;
            };
            let e = &mut self.evaluator;
            let started = std::time::Instant::now();
            let value = fold(e, f, &limits);
            silent_left = silent_left.saturating_sub(e.steps);
            if e.over_budget {
                over_budget.push((index, started.elapsed().as_micros() as u64));
            }
            if value.is_none() {
                e.restore();
                e.rebuild(&snapshot).map_err(|reason| ConstEvalError::Failed { index: 0, reason })?;
            }
            folded.push(value);
        }
        Ok(ConstEvalOutcome { snapshot, skipped: self.skipped, folded, over_budget, records })
    }

    /// The limits of an item, `None` for a silent one when what those have
    /// together is spent.
    fn item_limits(&self, silent: bool, silent_left: u64) -> Option<ComptimeLimits> {
        let steps = ComptimeLimits::SILENT_CALL_STEPS.min(silent_left);
        match silent {
            false => Some(*self.limits),
            true => (steps > 0).then_some(ComptimeLimits { steps, ..*self.limits }),
        }
    }

    /// Snapshot the `done` items' values; a silent or `startup_ok` item whose
    /// value has no snapshot form moves to `skipped`.
    fn capture(&mut self) -> Result<common::HeapSnapshot, ConstEvalError> {
        loop {
            let root = |&i: &usize| {
                let c = &self.consts[i];
                Root { slot: c.slot, value: self.evaluator.static_word(c.slot), kind: c.kind }
            };
            let roots: Vec<Root> = self.done.iter().map(root).collect();
            match snapshot::capture(&mut self.evaluator, &roots) {
                Ok(snapshot) => return Ok(snapshot),
                Err(mut e) => {
                    let c = &self.consts[self.done[e.root]];
                    if c.silent || c.startup_ok {
                        self.skipped.push(self.done.remove(e.root));
                    } else {
                        e.root = self.done[e.root];
                        return Err(ConstEvalError::Unsnapshottable(e));
                    }
                }
            }
        }
    }
}

/// The value of call `f`, or `None` when it fails.
fn fold(e: &mut Evaluator, f: &FoldCall, limits: &ComptimeLimits) -> Option<FoldValue> {
    // The call borrows its string arguments: they are dropped after it, and
    // so is the string it hands back.
    let mut args = Vec::with_capacity(f.args.len());
    let mut texts = Vec::new();
    for a in &f.args {
        args.push(match a {
            FoldValue::Word(w) => *w,
            FoldValue::Text(s) => {
                let s = e.string(s).ok()?;
                texts.push(s);
                s
            }
        });
    }
    let word = e.call(f.entry, &args, limits).ok()?;
    let value = if f.text { FoldValue::Text(e.text(word)?) } else { FoldValue::Word(word) };
    if f.text {
        texts.push(word);
    }
    for t in texts {
        e.drop_word(t);
    }
    Some(value)
}

/// What the run printed before it stopped. A native the host refused says
/// what to grant, and where in a library it was called does not help.
fn printed_text(printed: &Printed) -> String {
    let printed = printed.text();
    let (first, rest) = printed.split_once('\n').unwrap_or((&printed, ""));
    match first.strip_prefix("panic: ") {
        Some(msg) if msg.contains(" while compiling") || msg.contains("`--comptime-") => {
            let msg = msg.rsplit_once(" at ").map_or(msg, |(m, _)| m);
            if rest.is_empty() { msg.to_string() } else { format!("{msg}\n{rest}") }
        }
        _ => printed,
    }
}

/// The text of a failure: the run's own reason, else what it printed.
fn reason(why: Failure, printed: &Printed) -> String {
    let (otherwise, printed) = match why {
        Failure::Because(why) => return why,
        Failure::Panicked => ("it panicked", printed_text(printed)),
        Failure::Aborted => ("it aborted", printed_text(printed)),
    };
    if printed.is_empty() { otherwise.to_string() } else { printed }
}

/// Call macro `entry` with its input: the text it returns.
fn expand(e: &mut Evaluator, entry: u32, input: &str, limits: &ComptimeLimits) -> Result<String, String> {
    let out = e.string(input).and_then(|input| e.call(entry, &[input], limits));
    match out {
        Ok(word) => e.text(word).ok_or_else(|| "it did not return a string".to_string()),
        Err(why) => Err(reason(why, &e.printed)),
    }
}

/// A thread's evaluator for one expansion program. Holding the MIR `Arc`
/// keeps the program alive, so its address never names another one.
struct Warm {
    program: Arc<Vec<compiler::native_mir::NativeBody>>,
    evaluator: Evaluator,
}

/// The evaluators a thread keeps, the last used ones. Each holds a memory
/// of its own, and a module (`coil.wasm`) has 4 GiB for all of them.
const WARM_MOST: usize = if cfg!(target_family = "wasm") { 2 } else { 32 };

thread_local! {
    /// The last used one is the last.
    static WARM: RefCell<Vec<Warm>> = const { RefCell::new(Vec::new()) };
}

/// This thread's evaluator for `program`, or a new one.
fn take_evaluator(program: &CompiledExpansion) -> Result<Evaluator, String> {
    let warm = WARM.with(|warm| {
        let mut warm = warm.borrow_mut();
        let at = warm.iter().position(|w| Arc::ptr_eq(&w.program, &program.mir))?;
        Some(warm.remove(at).evaluator)
    });
    warm.map_or_else(|| Evaluator::new(Program::of(program, None)?), Ok)
}

fn keep_evaluator(program: &CompiledExpansion, evaluator: Evaluator) {
    let dropped = WARM.with(|warm| {
        let mut warm = warm.borrow_mut();
        let oldest = (warm.len() >= WARM_MOST).then(|| warm.remove(0));
        warm.push(Warm { program: program.mir.clone(), evaluator });
        oldest
    });
    drop(dropped);
}

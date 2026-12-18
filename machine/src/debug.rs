//! GDB-style debug stop controller for the runtime.
//!
//! Checks run only when a controller is attached (`unlikely`), so the normal
//! dispatch path stays cold when unused.

use std::collections::HashSet;

use crate::AddrHashBuilder;

/// Why the runtime paused for the debugger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    Breakpoint { pc: usize },
    Step,
    Next,
    Finish,
    Halt,
    Panic,
}

/// Single-step / finish bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum StepMode {
    #[default]
    None,
    /// Run one insn then stop before the next (`armed` flips after the first check).
    Stepi { armed: bool },
    /// Stop when source line changes (step into).
    StepLine {
        file: u32,
        line: u32,
        start_depth: usize,
    },
    /// Stop when line changes at ≤ start depth (step over).
    Next {
        file: u32,
        line: u32,
        start_depth: usize,
    },
    /// Stop when frame depth drops to `target_depth` or below.
    Finish { target_depth: usize },
}

/// Attached to the MIR interpreter for interactive / scripted debugging.
#[derive(Debug, Clone, Default)]
pub struct DebugController {
    breakpoints: HashSet<usize, AddrHashBuilder>,
    step_mode: StepMode,
    /// Ignore a breakpoint at this PC once (continue / stepi from a hit).
    skip_bp_pc: Option<usize>,
}

impl DebugController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn breakpoints(&self) -> &HashSet<usize, AddrHashBuilder> {
        &self.breakpoints
    }

    pub fn add_breakpoint(&mut self, pc: usize) -> bool {
        self.breakpoints.insert(pc)
    }

    pub fn clear_breakpoints(&mut self) {
        self.breakpoints.clear();
    }

    /// Stop before the next instruction, the first one of a run.
    pub fn stop_at_next(&mut self) {
        self.step_mode = StepMode::Stepi { armed: true };
    }

    pub fn set_stepi(&mut self) {
        self.step_mode = StepMode::Stepi { armed: false };
    }

    pub fn set_step_line(&mut self, file: u32, line: u32, start_depth: usize) {
        self.step_mode = StepMode::StepLine {
            file,
            line,
            start_depth,
        };
    }

    pub fn set_next(&mut self, file: u32, line: u32, start_depth: usize) {
        self.step_mode = StepMode::Next {
            file,
            line,
            start_depth,
        };
    }

    pub fn set_finish(&mut self, target_depth: usize) {
        self.step_mode = StepMode::Finish { target_depth };
    }

    pub fn clear_step(&mut self) {
        self.step_mode = StepMode::None;
    }

    pub fn skip_breakpoint_once(&mut self, pc: usize) {
        self.skip_bp_pc = Some(pc);
    }

    /// Decide whether to stop **before** executing the insn at `ip`.
    ///
    /// `loc` is `(file_index, line)` when the PC has a known debug loc.
    pub fn check_stop(
        &mut self,
        ip: usize,
        depth: usize,
        loc: Option<(u32, u32)>,
    ) -> Option<StopReason> {
        // Stepi: first visit arms; second visit stops.
        if let StepMode::Stepi { armed } = self.step_mode {
            if armed {
                self.step_mode = StepMode::None;
                return Some(StopReason::Step);
            }
            self.step_mode = StepMode::Stepi { armed: true };
        }

        // Finish: stopped once we've returned to the caller.
        if let StepMode::Finish { target_depth } = self.step_mode
            && depth <= target_depth
        {
            self.step_mode = StepMode::None;
            return Some(StopReason::Finish);
        }

        // Breakpoints (after stepi arming so stepi from a BP still works).
        if self.breakpoints.contains(&ip) {
            if self.skip_bp_pc == Some(ip) {
                self.skip_bp_pc = None;
            } else {
                return Some(StopReason::Breakpoint { pc: ip });
            }
        }

        // Source line step / next.
        match self.step_mode {
            StepMode::StepLine {
                file,
                line,
                start_depth: _,
            } => {
                if let Some((f, l)) = loc
                    && (f != file || l != line)
                {
                    self.step_mode = StepMode::None;
                    return Some(StopReason::Step);
                }
            }
            StepMode::Next {
                file,
                line,
                start_depth,
            } => {
                if depth < start_depth {
                    self.step_mode = StepMode::None;
                    return Some(StopReason::Next);
                }
                if depth == start_depth
                    && let Some((f, l)) = loc
                    && (f != file || l != line)
                {
                    self.step_mode = StepMode::None;
                    return Some(StopReason::Next);
                }
            }
            _ => {}
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stepi_stops_on_second_check() {
        let mut c = DebugController::new();
        c.set_stepi();
        assert_eq!(c.check_stop(10, 1, None), None);
        assert_eq!(c.check_stop(11, 1, None), Some(StopReason::Step));
    }

    #[test]
    fn breakpoint_hits_and_skip_once() {
        let mut c = DebugController::new();
        c.add_breakpoint(5);
        assert_eq!(
            c.check_stop(5, 1, None),
            Some(StopReason::Breakpoint { pc: 5 })
        );
        c.skip_breakpoint_once(5);
        assert_eq!(c.check_stop(5, 1, None), None);
        assert_eq!(
            c.check_stop(5, 1, None),
            Some(StopReason::Breakpoint { pc: 5 })
        );
    }

    #[test]
    fn next_stops_on_line_change_at_same_depth() {
        let mut c = DebugController::new();
        c.set_next(0, 3, 2);
        assert_eq!(c.check_stop(1, 2, Some((0, 3))), None);
        assert_eq!(c.check_stop(2, 3, Some((0, 99))), None); // inside callee
        assert_eq!(c.check_stop(3, 2, Some((0, 4))), Some(StopReason::Next));
    }

    #[test]
    fn next_stops_when_returning_below_start_depth() {
        let mut c = DebugController::new();
        c.set_next(0, 3, 2);
        assert_eq!(c.check_stop(1, 1, Some((0, 3))), Some(StopReason::Next));
    }

    #[test]
    fn step_line_stops_on_line_or_file_change() {
        let mut c = DebugController::new();
        c.set_step_line(0, 3, 1);
        assert_eq!(c.check_stop(1, 1, Some((0, 3))), None);
        assert_eq!(c.check_stop(2, 2, Some((0, 3))), None); // into callee, same line
        assert_eq!(c.check_stop(3, 2, Some((0, 4))), Some(StopReason::Step));

        c.set_step_line(0, 3, 1);
        assert_eq!(c.check_stop(4, 1, Some((1, 3))), Some(StopReason::Step));
    }

    #[test]
    fn finish_stops_at_or_below_target_depth() {
        let mut c = DebugController::new();
        c.set_finish(1);
        assert_eq!(c.check_stop(10, 2, None), None);
        assert_eq!(c.check_stop(11, 1, None), Some(StopReason::Finish));

        c.set_finish(1);
        assert_eq!(c.check_stop(12, 0, None), Some(StopReason::Finish));
    }

    #[test]
    fn stepi_from_breakpoint_skip_then_step() {
        let mut c = DebugController::new();
        c.add_breakpoint(5);
        c.set_stepi();
        c.skip_breakpoint_once(5);
        // First visit: arm stepi and consume skip; do not stop.
        assert_eq!(c.check_stop(5, 1, None), None);
        assert_eq!(c.check_stop(6, 1, None), Some(StopReason::Step));
    }
}

/// A heap object as the debugger sees it (words stay untyped; the debugger
/// renders them with compile-time types). `Value` is `Debug` only in debug
/// builds, so this is too.
#[cfg_attr(debug_assertions, derive(Debug))]
#[derive(Clone)]
pub enum DebugObject {
    Str(String),
    /// Class instance in slot mode: fields in declaration order.
    Instance {
        type_id: u32,
        fields: Vec<common::Value>,
    },
    Array(Vec<common::Value>),
    Tuple(Vec<common::Value>),
    Enum {
        tag: u32,
        payload: Vec<common::Value>,
    },
    /// Some other object kind (stream, thread, …).
    Other(&'static str),
}

/// A task of the scheduler, for a debugger (DAP lists them as threads).
#[derive(Clone, Debug)]
pub struct DebugTask {
    pub id: u64,
    /// `main` for the root task, else `task N`.
    pub name: String,
    /// `running`, `ready`, `blocked (join)`, …
    pub state: String,
    pub frames: DebugTaskFrames,
}

/// Where a task's call chain is.
#[derive(Clone, Debug)]
pub enum DebugTaskFrames {
    /// Live frames on the stack (machine frame indices, bottom first):
    /// the running task, and the root task while a child runs above it.
    Live(std::ops::Range<usize>),
    /// A suspended child task's saved frames: their pcs, bottom first.
    Saved(Vec<usize>),
}

/// The heap object at `v` (a bare or `| 1`-tagged address), if any.
pub fn object_view(heap: &crate::memory::Heap, v: common::Value) -> Option<DebugObject> {
    use crate::memory::Object;
    let addr = v.bits() & !1;
    if addr == 0 {
        return None;
    }
    Some(match heap.find_object_by_addr(addr)? {
        Object::String(gc) => DebugObject::Str(gc.as_ref().data.to_string()),
        Object::Instance(gc) => {
            let inst = gc.as_ref();
            DebugObject::Instance {
                type_id: inst.type_id,
                fields: inst.slots().to_vec(),
            }
        }
        Object::Array(gc) => DebugObject::Array(gc.as_ref().to_vec()),
        Object::Enum(gc) if gc.as_ref().is_tuple() => {
            DebugObject::Tuple(gc.as_ref().elements().to_vec())
        }
        Object::Enum(gc) => {
            let e = gc.as_ref();
            DebugObject::Enum {
                tag: e.tag,
                payload: e.payload.to_vec(),
            }
        }
        Object::Coroutine(_) => DebugObject::Other("coroutine"),
        Object::Fn(_) => DebugObject::Other("fn"),
        _ => DebugObject::Other("object"),
    })
}

/// `v` as `print` shows a word of no known type.
pub fn format_word(heap: &crate::memory::Heap, v: common::Value) -> String {
    crate::format::stringify_value(heap, v)
}

/// A heap's memory as `info memory` shows it: the program's strategy, its
/// live objects by kind and by who frees them, and what its collector and
/// regions did.
#[derive(Clone, Debug, Default)]
pub struct DebugMemory {
    /// The strategy's name on `fn main` (`Counting`, `Arena`, …).
    pub strategy: &'static str,
    /// Its `--memory` name (`rc`, `arena`, …).
    pub flag: &'static str,
    pub objects: usize,
    pub bytes: usize,
    /// Objects a count frees (every one under `Counting`; resource objects
    /// under the others).
    pub counted: usize,
    /// Objects the tracing collector frees (`MarkSweep`).
    pub traced: usize,
    /// Objects no count change touches and no collector frees: constants,
    /// interned strings, and under the arena every object but a resource.
    pub immortal: usize,
    /// Live objects and their bytes by kind, the most bytes first.
    pub by_kind: Vec<(&'static str, usize, usize)>,
    /// Collections run on this heap (the cycle collector's or the tracing
    /// collector's).
    pub collections: u64,
    /// Regions open at the stop.
    pub regions: usize,
}

/// The memory of `heap` at a stop.
pub fn memory_view(heap: &crate::memory::Heap) -> DebugMemory {
    use crate::memory::GcSized;
    let strategy = heap.memory();
    let mut m = DebugMemory {
        strategy: strategy.type_name(),
        flag: strategy.name(),
        collections: heap.cycle_runs(),
        regions: heap.region_depth(),
        ..DebugMemory::default()
    };
    let mut by_kind: std::collections::BTreeMap<&'static str, (usize, usize)> =
        std::collections::BTreeMap::new();
    for o in heap.objects() {
        let size = o.size();
        m.objects += 1;
        m.bytes += size;
        if o.is_traced() {
            m.traced += 1;
        } else if o.rc_count() == crate::memory::COUNT_IMMORTAL {
            m.immortal += 1;
        } else {
            m.counted += 1;
        }
        let e = by_kind.entry(crate::memory::kind_name(o)).or_default();
        e.0 += 1;
        e.1 += size;
    }
    m.by_kind = by_kind.into_iter().map(|(k, (n, b))| (k, n, b)).collect();
    m.by_kind.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(b.0)));
    m
}

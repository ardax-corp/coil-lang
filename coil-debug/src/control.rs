//! When the program stops for the debugger: its breakpoints and step mode.

use std::collections::HashSet;

/// Why the program stopped.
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
#[derive(Debug, Clone, PartialEq, Eq)]
#[derive(Default)]
pub enum StepMode {
    #[default]
    None,
    /// Stop before the next op.
    Stepi,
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
    Finish {
        target_depth: usize,
    },
}

/// Asked before each op of the program ([`crate::debugger`]).
#[derive(Debug, Clone, Default)]
pub struct DebugController {
    breakpoints: HashSet<usize>,
    step_mode: StepMode,
}


impl DebugController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_breakpoint(&mut self, pc: usize) -> bool {
        self.breakpoints.insert(pc)
    }

    pub fn clear_breakpoints(&mut self) {
        self.breakpoints.clear();
    }

    /// Stop before the next instruction, the first one of a run.
    pub fn stop_at_next(&mut self) {
        self.step_mode = StepMode::Stepi;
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

    /// Decide whether to stop **before** executing op `ip`.
    ///
    /// `loc` is `(file_index, line)` of the op, when it has one.
    pub fn check_stop(
        &mut self,
        ip: usize,
        depth: usize,
        loc: Option<(u32, u32)>,
    ) -> Option<StopReason> {
        if self.step_mode == StepMode::Stepi {
            self.step_mode = StepMode::None;
            return Some(StopReason::Step);
        }

        // Finish: stopped once we've returned to the caller.
        if let StepMode::Finish { target_depth } = self.step_mode
            && depth <= target_depth
        {
            self.step_mode = StepMode::None;
            return Some(StopReason::Finish);
        }

        if self.breakpoints.contains(&ip) {
            return Some(StopReason::Breakpoint { pc: ip });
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
    fn stops_at_the_next_op_and_at_breakpoints() {
        let mut c = DebugController::new();
        c.add_breakpoint(5);
        c.stop_at_next();
        assert_eq!(c.check_stop(10, 1, None), Some(StopReason::Step));
        assert_eq!(c.check_stop(11, 1, None), None);
        assert_eq!(c.check_stop(5, 1, None), Some(StopReason::Breakpoint { pc: 5 }));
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
}

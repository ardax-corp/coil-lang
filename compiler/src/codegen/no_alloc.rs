//! `#[no_alloc]`: a function the compile refuses when its code allocates,
//! counts a reference, copies on write or frees, or calls code that may
//! (memory strategy plan, step 1). A memory strategy's fast paths are such
//! functions: they work on addresses (`mem::raw`) and must not reach the
//! memory events they implement.
//!
//! The check reads each `#[no_alloc]` body and the bodies it calls as the
//! program's code has them once lowered and finished for the build's
//! strategy (`--memory`): count operations and reuse inserted, pair
//! returns in registers. It reads them before the MIR passes, so the
//! answer does not change with the optimization level.

use super::*;
use crate::mir::{MirAllocKind, MirInst, MirTy, NativeBody};
use common::{DEBUG_FILE_UNKNOWN, EffectFlags, HostReach};

/// A `#[no_alloc]` function's event, or its call of code with one.
#[derive(Debug, Clone)]
pub struct NoAllocViolation {
    /// The source file of the event, as codegen recorded it.
    pub file: String,
    pub range: std::ops::Range<usize>,
    pub text: String,
}

impl NoAllocViolation {
    pub fn message(&self) -> Message {
        let mut message = Message::error(ErrorCode::NoAllocViolation, self.text.clone(), self.range.clone());
        message.with_help("a `#[no_alloc]` function works on numbers and addresses (`mem::raw`); move the allocation to its caller".to_string());
        message
    }
}

/// Why a body is not free of memory events: its first event, or a call of
/// a body that has one.
#[derive(Clone)]
enum Why {
    Event { what: &'static str },
    Calls { callee: usize },
}

/// The values of `func` that are never freed, so counting them is no
/// event: string-table constants (a `#[realtime]` function's own name),
/// and the library handle, function id and C address an `extern` call
/// takes, which are its module's statics for the program's life (#3532).
fn constants(func: &crate::mir::MirFunc) -> HashSet<crate::mir::ValueId> {
    func.blocks.iter().flat_map(|b| &b.insts).flat_map(|i| match i {
        MirInst::String { dest, .. } => vec![*dest],
        MirInst::ExternCall { args, .. } => args.iter().take(3).copied().collect(),
        _ => Vec::new(),
    }).collect()
}

/// The memory event `inst` is, if any. A call is not one here: its callee
/// decides.
fn event(inst: &MirInst, func: &crate::mir::MirFunc, constants: &HashSet<crate::mir::ValueId>) -> Option<&'static str> {
    Some(match inst {
        MirInst::RcInc { src, .. } | MirInst::RcDec { src, .. } if constants.contains(src) => return None,
        MirInst::Alloc { kind, .. } => match kind {
            MirAllocKind::Array | MirAllocKind::Lanes { .. } => "allocates an array",
            MirAllocKind::Object { .. } => "allocates an object",
            MirAllocKind::Enum { .. } | MirAllocKind::DropEnum { .. } => "allocates an enum value",
            MirAllocKind::Coro { .. } => "allocates a coroutine",
            MirAllocKind::Fn { .. } | MirAllocKind::PolyFn { .. } | MirAllocKind::PolyFnCapture { .. } => "allocates a function value",
        },
        MirInst::AllocAt { .. } => "allocates an object",
        MirInst::Stringify { .. } => "builds a string",
        MirInst::ArrayPush { .. } | MirInst::LanePush { .. } => "may grow an array",
        MirInst::LanesToWords { .. } => "boxes an array's elements",
        MirInst::VecLoop { kind: crate::mir::VecLoopKind::Push { .. }, .. } => "may grow an array",
        MirInst::Cow { .. } | MirInst::CowIndex { .. } | MirInst::CowPin { .. } => "may copy a shared value before writing it",
        MirInst::RcInc { .. } => "counts a reference",
        MirInst::RcDec { .. } => "releases a reference, which may free",
        MirInst::RcReuse { .. } => "reuses a dying object's memory",
        MirInst::FreeEarly { .. } => "frees an object",
        MirInst::Print { .. } => "prints",
        MirInst::CallIndirect { .. } => "calls a function value, whose code the check cannot see",
        MirInst::Ffi { .. } => "makes a dynamic FFI call",
        MirInst::ResumeCoro { .. } | MirInst::Yield { .. } => "switches coroutines",
        MirInst::HostInvoke { native_id, dest, .. } => host_event(*native_id, func.ty(*dest))?,
        _ => return None,
    })
}

/// A host native allowed in a `#[no_alloc]` body: one that does not reach
/// the runtime (a leaf), makes no object and grows no array. `mem::raw`
/// writes may change any memory, which is what they are for, and the
/// strategy natives (`mem::raw::heap`, `mem::counting`) are a strategy's
/// own paths, which its `#[no_alloc]` hooks call (a region's refill maps
/// a chunk and makes no object); the realtime
/// watch's enter and exit only keep counts of their own.
fn host_event(id: u16, result: MirTy) -> Option<&'static str> {
    if (common::MEM_LOAD8_ID..=common::MEM_LAYOUT_ID).contains(&id)
        || id == common::MEM_REGION_REFILL_ID
        || (common::MEM_OS_MAP_ID..=common::MEM_OS_PAGE_SIZE_ID).contains(&id)
        || (common::MEM_HOST_AVAILABLE_ID..=common::MEM_HOST_FREE_ID).contains(&id)
        || id == common::MEM_RELEASE_WORD_ID
        || id == common::MEM_RELEASE_TREE_ID
        || id == common::REALTIME_ENTER_ID || id == common::REALTIME_EXIT_ID {
        return None;
    }
    let Some(row) = common::HOST_NATIVES.get(id as usize) else {
        return Some("calls a host native the check does not know");
    };
    let fx = row.effects;
    if !matches!(row.reach, HostReach::Leaf) {
        Some("calls a host native that may allocate or collect")
    } else if fx.contains(EffectFlags::ALLOC) || result.is_heap_word() || matches!(result, MirTy::Value | MirTy::MaybeObj) {
        Some("calls a host native that returns a new object")
    } else if fx.contains(EffectFlags::RESIZE) {
        Some("calls a host native that may grow an array")
    } else {
        None
    }
}

impl Compiler {
    /// Each event of a `#[no_alloc]` body, and each call it makes of a body
    /// that has one, for the memory strategy `memory`.
    pub(super) fn no_alloc_violations(&self, memory: common::MemoryStrategy) -> Vec<NoAllocViolation> {
        let funcs = self.bodies.funcs();
        if !funcs.iter().any(|f| f.no_alloc.is_some()) {
            return Vec::new();
        }
        let by_label: HashMap<crate::bodies::Label, usize> = funcs.iter().enumerate().filter_map(|(i, f)| Some((f.entry?, i))).collect();
        // The `#[no_alloc]` bodies and what they call.
        let mut keep = vec![false; funcs.len()];
        let mut stack: Vec<usize> = (0..funcs.len()).filter(|&i| funcs[i].no_alloc.is_some()).collect();
        while let Some(i) = stack.pop() {
            if std::mem::replace(&mut keep[i], true) {
                continue;
            }
            let Some(mir) = funcs[i].mir.as_deref() else { continue };
            for inst in mir.blocks.iter().flat_map(|b| &b.insts) {
                if let MirInst::Call { target, .. } = inst
                    && let Some(&j) = by_label.get(target)
                {
                    stack.push(j);
                }
            }
        }
        let checked: Vec<&crate::bodies::Body> = funcs.iter().zip(&keep).filter(|(_, k)| **k).map(|(f, _)| f).collect();
        let bodies: Vec<NativeBody> = checked
            .iter()
            .filter_map(|f| Some(NativeBody { name: f.name.clone(), entry: f.entry, mir: (**f.mir.as_ref()?).clone() }))
            .collect();
        let bodies = crate::mir::finish_for_check(bodies, memory);
        let no_alloc: HashMap<&str, DebugLoc> = checked.iter().filter_map(|f| Some((f.name.as_str(), f.no_alloc?))).collect();
        let index: HashMap<crate::bodies::Label, usize> = bodies.iter().enumerate().filter_map(|(i, b)| Some((b.entry?, i))).collect();

        // Each body's first event, then the calls of bodies that have one,
        // until nothing changes: a cycle of calls with no event is clean.
        let mut why: Vec<Option<Why>> = bodies
            .iter()
            .map(|b| {
                let f = &b.mir;
                let consts = constants(f);
                f.blocks.iter().flat_map(|bl| &bl.insts).find_map(|i| Some(Why::Event { what: event(i, f, &consts)? }))
            })
            .collect();
        loop {
            let mut changed = false;
            for i in 0..bodies.len() {
                if why[i].is_some() {
                    continue;
                }
                let f = &bodies[i].mir;
                let found = f.blocks.iter().flat_map(|b| &b.insts).find_map(|inst| {
                    let MirInst::Call { target, .. } = inst else { return None };
                    match index.get(target) {
                        Some(&j) => why[j].as_ref().map(|_| Why::Calls { callee: j }),
                        None => Some(Why::Event { what: "calls code the check cannot see" }),
                    }
                });
                if found.is_some() {
                    why[i] = found;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        let mut out = Vec::new();
        for b in &bodies {
            let Some(&fn_loc) = no_alloc.get(b.name.as_str()) else { continue };
            let f = &b.mir;
            let consts = constants(f);
            let shown = super::capabilities::shown_fn(&b.name);
            // One report per kind of event and place.
            let mut seen = HashSet::default();
            for inst in f.blocks.iter().flat_map(|bl| &bl.insts) {
                let text = match inst {
                    MirInst::Call { target, .. } => match index.get(target).map(|&j| (j, why[j].as_ref())) {
                        Some((j, Some(_))) => format!("calls {}, which {}", super::capabilities::shown_fn(&bodies[j].name), self.reason(&bodies, &why, j, 0)),
                        Some((_, None)) => continue,
                        None => "calls code the check cannot see".to_string(),
                    },
                    _ => match event(inst, f, &consts) {
                        Some(what) => what.to_string(),
                        None => continue,
                    },
                };
                let (loc, inlined) = self.call_site(f.op_loc(inst.dest()));
                let loc = if loc.file == DEBUG_FILE_UNKNOWN || !loc.is_known() { fn_loc } else { loc };
                if !seen.insert((text.clone(), loc.file, loc.start_byte)) {
                    continue;
                }
                let via = inlined.map(|c| format!(" (in {}, inlined here)", super::capabilities::shown_fn(&c))).unwrap_or_default();
                out.push(self.no_alloc_violation(loc, format!("`#[no_alloc]` function {shown} {text}{via}")));
            }
        }
        out
    }

    /// Why body `i` is not free of memory events, following its calls a
    /// few levels down.
    fn reason(&self, bodies: &[NativeBody], why: &[Option<Why>], i: usize, depth: usize) -> String {
        match &why[i] {
            Some(Why::Event { what }) => what.to_string(),
            Some(Why::Calls { callee, .. }) if depth < 4 => {
                format!("calls {}, which {}", super::capabilities::shown_fn(&bodies[*callee].name), self.reason(bodies, why, *callee, depth + 1))
            }
            Some(Why::Calls { callee, .. }) => format!("calls {}, which may allocate", super::capabilities::shown_fn(&bodies[*callee].name)),
            None => "may allocate".to_string(),
        }
    }

    /// `loc`, or for code inlining spliced in, the call it replaced in the
    /// body it was spliced into, with the outermost callee's name.
    fn call_site(&self, mut loc: DebugLoc) -> (DebugLoc, Option<String>) {
        let scopes = self.inline_scopes.borrow();
        let mut callee = None;
        let mut guard = 0;
        while loc.scope != 0 && guard < 64 {
            let Some(s) = scopes.0.get(loc.scope as usize - 1) else { break };
            callee = Some(s.callee.clone());
            loc = s.call;
            guard += 1;
        }
        (loc, callee)
    }

    fn no_alloc_violation(&self, loc: DebugLoc, text: String) -> NoAllocViolation {
        let file = self.source_file_list.get(loc.file as usize).cloned().unwrap_or_default();
        NoAllocViolation { file, range: loc.start_byte as usize..loc.end_byte.max(loc.start_byte + 1) as usize, text }
    }

    /// Report [`Self::no_alloc_violations`] as messages (a single-module
    /// [`Self::compile`]).
    pub(super) fn report_no_alloc_violations(&mut self) {
        for v in self.take_no_alloc_violations() {
            self.messages.push(v.message());
        }
    }

    /// What the check found when [`Self::finalize_bodies`] ran.
    pub fn take_no_alloc_violations(&mut self) -> Vec<NoAllocViolation> {
        std::mem::take(&mut self.no_alloc_found)
    }
}

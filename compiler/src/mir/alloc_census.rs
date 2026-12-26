//! Where each allocation's object goes (`COIL_ALLOC_CENSUS`): a
//! measuring aid for allocation elimination, not an analysis any pass
//! trusts.
//!
//! Each `Alloc` / `AllocAt` of a body falls in the first class that fits,
//! following its word through aliases (a barrier's destination, a
//! copy-on-write share or unique, a φ):
//!
//! - [`Fate::Local`]: only read and written field by field, matched on or
//!   counted in its body;
//! - [`Fate::Phi`]: the same, but through a φ;
//! - [`Fate::Call`]: also passed to a call of a compiled body;
//! - [`Fate::Returned`]: also handed back by the body;
//! - [`Fate::Escapes`]: stored into another object or a static, passed to
//!   the runtime, yielded, or anything else.

use rustc_hash::FxHashMap as HashMap;

use super::func::MirFunc;
use super::inst::{MirInst, Terminator, ValueId};

/// Where one allocation's object may go.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Fate {
    Local,
    Phi,
    Call,
    Returned,
    Escapes,
}

impl Fate {
    pub const ALL: [Fate; 5] = [Fate::Local, Fate::Phi, Fate::Call, Fate::Returned, Fate::Escapes];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Fate::Local => "local",
            Fate::Phi => "phi",
            Fate::Call => "call",
            Fate::Returned => "returned",
            Fate::Escapes => "escapes",
        }
    }
}

/// The fate of every allocation of `f`, by its destination.
#[must_use]
pub fn fates(f: &MirFunc) -> HashMap<ValueId, Fate> {
    // Every use of each value: (block, inst index or `None` for the
    // terminator).
    let mut uses: HashMap<ValueId, Vec<(usize, Option<usize>)>> = HashMap::default();
    for (b, block) in f.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            for v in inst.operands() {
                uses.entry(v).or_default().push((b, Some(i)));
            }
        }
        if let Some(t) = &block.term {
            for v in t.uses() {
                uses.entry(v).or_default().push((b, None));
            }
        }
    }
    let mut out = HashMap::default();
    for block in &f.blocks {
        for inst in &block.insts {
            if let MirInst::Alloc { dest, .. } | MirInst::AllocAt { dest, .. } | MirInst::Call { dest, .. } = inst {
                out.insert(*dest, fate(f, &uses, *dest));
            }
        }
    }
    out
}

fn fate(f: &MirFunc, uses: &HashMap<ValueId, Vec<(usize, Option<usize>)>>, root: ValueId) -> Fate {
    let mut worst = Fate::Local;
    let mut seen = vec![root];
    let mut work = vec![root];
    let mut alias = |v: ValueId, work: &mut Vec<ValueId>| {
        if !seen.contains(&v) {
            seen.push(v);
            work.push(v);
        }
    };
    while let Some(v) = work.pop() {
        for &(b, at) in uses.get(&v).map_or(&[][..], Vec::as_slice) {
            let Some(i) = at else {
                // Any other terminator tests its tag, or the word itself.
                if let Some(Terminator::Return { .. }) = f.blocks[b].term.as_ref() {
                    worst = worst.max(Fate::Returned);
                }
                continue;
            };
            let inst = &f.blocks[b].insts[i];
            match inst {
                MirInst::ProductLoad { object, .. } if *object == v => {}
                MirInst::MatchPayload { scrutinee, .. } if *scrutinee == v => {}
                MirInst::HeapFieldStore { object, value, .. } if *object == v && *value != v => {}
                MirInst::Index { array, index, .. } if *array == v && *index != v => {}
                MirInst::StoreIndex { array, index, value, .. } if *array == v && *index != v && *value != v => {}
                MirInst::ArrayLen { .. }
                | MirInst::RcInc { .. }
                | MirInst::RcDec { .. }
                | MirInst::FreeEarly { .. }
                | MirInst::KeepAlive { .. }
                | MirInst::ClearWord { .. }
                | MirInst::CowPin { .. }
                | MirInst::CowUnpin { .. } => {}
                MirInst::RcReuse { .. } => {}
                MirInst::Cow { dest, src, field: None, .. } if *src == v => alias(*dest, &mut work),
                MirInst::Cow { src, field: Some(_), .. } if *src == v => {}
                MirInst::GcBarrier { dest, object, .. } if *object == v => alias(*dest, &mut work),
                MirInst::Cast { dest, .. } => alias(*dest, &mut work),
                MirInst::Phi { dest, .. } => {
                    worst = worst.max(Fate::Phi);
                    alias(*dest, &mut work);
                }
                MirInst::Call { target, .. } => {
                    if worst < Fate::Call && std::env::var_os("COIL_ALLOC_CENSUS_WHY").is_some() {
                        WHY.with(|w| w.borrow_mut().insert((f.name.clone(), root), format!("call {target:?} in {}", f.name)));
                    }
                    worst = worst.max(Fate::Call);
                }
                MirInst::HomeStore { .. } => {}
                _ => {
                    if std::env::var_os("COIL_ALLOC_CENSUS_WHY").is_some() {
                        let d = format!("{inst:?}");
                        let name: String = d.chars().take_while(|c| c.is_alphanumeric()).collect();
                        let extra = match inst {
                            MirInst::HostInvoke { native_id, .. } => format!(" {native_id}"),
                            MirInst::Call { target, .. } => format!(" {target:?}"),
                            _ => String::new(),
                        };
                        WHY.with(|w| w.borrow_mut().insert((f.name.clone(), root), format!("{name}{extra} in {}", f.name)));
                    }
                    return Fate::Escapes;
                }
            }
        }
    }
    worst
}

thread_local! {
    /// `COIL_ALLOC_CENSUS_WHY`: the use that made each escaping value escape.
    pub static WHY: std::cell::RefCell<HashMap<(String, ValueId), String>> = std::cell::RefCell::new(HashMap::default());
}

/// Dynamic counts by fate, which `COIL_ALLOC_CENSUS` engines add to and
/// print at exit.
pub mod tally {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::Fate;

    static COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
    /// Returned objects by where they end: fate in the caller (not
    /// `Returned`) and how many frames up, 1 to 4 (4: four or more).
    static UP: [[AtomicU64; 4]; 5] = [const { [const { AtomicU64::new(0) }; 4] }; 5];

    static REASONS: std::sync::Mutex<Vec<(String, u64)>> = std::sync::Mutex::new(Vec::new());

    /// Count one escape for `why`.
    pub fn add_why(why: &str) {
        let mut r = REASONS.lock().unwrap();
        match r.iter_mut().find(|(w, _)| w == why) {
            Some((_, n)) => *n += 1,
            None => r.push((why.to_string(), 1)),
        }
    }

    pub fn add_up(fate: Fate, levels: usize) {
        UP[fate as usize][levels.clamp(1, 4) - 1].fetch_add(1, Ordering::Relaxed);
    }

    /// Whether `COIL_ALLOC_CENSUS` is set.
    pub fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("COIL_ALLOC_CENSUS").is_some_and(|v| !v.is_empty() && v != "0"))
    }

    pub fn add(fate: Fate) {
        COUNTS[fate as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// The counts, one line, to stderr.
    pub fn report() {
        let total: u64 = COUNTS.iter().map(|c| c.load(Ordering::Relaxed)).sum();
        let parts: Vec<String> = Fate::ALL.iter().map(|f| format!("{}={}", f.name(), COUNTS[*f as usize].load(Ordering::Relaxed))).collect();
        eprintln!("alloc census: total={total} {}", parts.join(" "));
        for f in Fate::ALL {
            let row: Vec<u64> = UP[f as usize].iter().map(|c| c.load(Ordering::Relaxed)).collect();
            if row.iter().any(|&c| c > 0) {
                eprintln!("  returned, then {} up 1/2/3/4+: {:?}", f.name(), row);
            }
        }
        let mut r = REASONS.lock().unwrap().clone();
        r.sort_by_key(|b| std::cmp::Reverse(b.1));
        for (w, n) in r.iter().take(25) {
            eprintln!("  why {n}: {w}");
        }
    }
}

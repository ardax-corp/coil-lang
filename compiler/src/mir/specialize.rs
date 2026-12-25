//! Per-body MIR specialization.

use crate::opt::OptimizeOptions;

/// The MIR passes run on a body at `opts`' level: the folds, loop passes,
/// SROA and the loop rewrites (`copy_until`, `byte_scan`, `bulk_push`,
/// `vec_loops`), then a CFG cleanup ([`crate::mir::cfg_simplify`]). Both
/// engines take this MIR (`native_capture`).
///
/// Under `--opt-stats` each pass's time and hits go to the window's
/// [`crate::OptStats::mir_passes`]; without it no clock is read.
pub fn optimize_mir(func: &mut crate::mir::MirFunc, opts: &OptimizeOptions) {
    let mut p = Passes::new();
    passes(func, opts, &mut p);
    // Last, over what every pass left: one block for each run of
    // single-entry jumps, no forwarding blocks, no `brif c, X, X`.
    if opts.mir_fold && p.run(func, "cfg_simplify", crate::mir::cfg_simplify) > 0 {
        check_after(func, "cfg_simplify");
    }
    p.finish();
}

/// What each MIR pass of one body cost, kept only under `--opt-stats`.
struct Passes {
    tally: Option<Vec<crate::opt::MirPassStat>>,
}

impl Passes {
    fn new() -> Self {
        Self { tally: crate::opt::mir_pass_timing().then(Vec::new) }
    }

    /// Run `pass` on `func`, timed when stats are on; its count.
    fn run(&mut self, func: &mut crate::mir::MirFunc, name: &'static str, pass: fn(&mut crate::mir::MirFunc) -> usize) -> usize {
        let Some(tally) = &mut self.tally else {
            return pass(func);
        };
        let start = std::time::Instant::now();
        let hits = pass(func);
        let ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let at = match tally.iter().position(|t| t.name == name) {
            Some(at) => at,
            None => {
                tally.push(crate::opt::MirPassStat { name, ..Default::default() });
                tally.len() - 1
            }
        };
        let t = &mut tally[at];
        t.ns += ns;
        t.runs += 1;
        t.changed = t.changed.max(usize::from(hits > 0));
        hits
    }

    fn finish(self) {
        if let Some(tally) = self.tally {
            crate::opt::note_mir_body(&tally);
        }
    }
}

fn passes(func: &mut crate::mir::MirFunc, opts: &OptimizeOptions, p: &mut Passes) {
    // `-O0` / `-Og` run none of these; `-O1` only the folds.
    if opts.mir_fold {
        p.run(func, "sccp", crate::mir::sccp);
        check_after(func, "sccp");
    }
    // A back edge that sets a flag the loop's test reads (`ended = true`)
    // leaves the loop there; SCCP then folds the flag out of the test.
    if opts.mir_loop && p.run(func, "thread_loop_exits", crate::mir::thread_loop_exits) > 0 {
        check_after(func, "thread_loop_exits");
        p.run(func, "sccp", crate::mir::sccp);
        check_after(func, "sccp");
    }
    if opts.mir_loop {
        loop_opts(func, p);
        // A nest walking memory across its rows walks along them instead;
        // the inner loop's row base is then invariant: hoist it.
        if p.run(func, "interchange_loops", crate::mir::interchange_loops) > 0 {
            check_after(func, "interchange_loops");
            loop_opts(func, p);
        }
        // A branch on a flag the loop does not change picks one of two
        // copies of the loop, ahead of it; in each the flag is a constant.
        if p.run(func, "unswitch_loops", crate::mir::unswitch_loops) > 0 {
            check_after(func, "unswitch_loops");
            loop_opts(func, p);
        }
    }
    // A slot's copy-on-write check made twice in a block runs once, and a
    // loop's checks on what it does not change run ahead of it.
    // A unique check whose result is only read (a payload an inlined
    // lambda reads) is its source.
    if opts.mir_fold && p.run(func, "drop_read_only_uniques", crate::mir::drop_read_only_uniques) > 0 {
        check_after(func, "drop_read_only_uniques");
    }
    if opts.mir_loop {
        let dropped = p.run(func, "dedup_cow_checks", crate::mir::dedup_cow_checks);
        check_after(func, "dedup_cow_checks");
        if p.run(func, "hoist_cow_checks", crate::mir::hoist_cow_checks) + dropped > 0 {
            check_after(func, "hoist_cow_checks");
            loop_opts(func, p);
        }
    }
    if opts.mir_fold {
        p.run(func, "instcombine", crate::mir::instcombine);
        check_after(func, "instcombine");
        p.run(func, "destprop", crate::mir::destprop);
        check_after(func, "destprop");
    }
    if opts.mir_loop {
        p.run(func, "strength_reduce", crate::mir::strength_reduce);
        check_after(func, "strength_reduce");
        p.run(func, "cse", crate::mir::cse);
        check_after(func, "cse");
        // `self.n = a; ...; self.n = b` in one block: the first store is
        // never read.
        if crate::mir::dead_field_stores(func) > 0 {
            check_after(func, "dead_field_stores");
        }
        // Values GVN shares across blocks make reads equal that were not
        // (`v[t + 1]` with `t + 1` computed again in a branch): a second
        // CSE shares those (#3099).
        if p.run(func, "gvn", crate::mir::gvn) > 0 {
            check_after(func, "gvn");
            p.run(func, "cse", crate::mir::cse);
            check_after(func, "cse");
        } else {
            check_after(func, "gvn");
        }
        // A range check a dominating test decides (`for i in 0..b.len()`
        // around `b.get(i)`, `if j + 2 < len` around `get(j)` and
        // `get(j + 2)`): its branch a jump. After CSE / GVN, which make the
        // test's `j + 2` and `len` the check's.
        if p.run(func, "range_fold", crate::mir::range_fold) > 0 {
            check_after(func, "range_fold");
        }
    }
    // A compare a dominating branch decides (`if i < 1` past a checked
    // `requires i >= 1`, an inlined callee's test of what its caller
    // tested): its value, and a branch on it a jump.
    if opts.mir_fold && crate::mir::cond_fold(func) > 0 {
        check_after(func, "cond_fold");
    }
    // A fresh tuple read item by item (a flat wide field's) is its items.
    if opts.mir_fold && p.run(func, "forward_tuple_loads", crate::mir::forward_tuple_loads) > 0 {
        check_after(func, "forward_tuple_loads");
    }
    // S2f: reuse the mutated array after StoreIndex (drop rematerialized Alloc).
    p.run(func, "sroa", crate::mir::sroa);
    check_after(func, "sroa");
    // An object made on each path into a φ and only read field by field
    // after it (`find_in(..) ?? new Span(..)`) is its fields' φs.
    p.run(func, "phi_sroa", crate::mir::phi_sroa);
    check_after(func, "phi_sroa");
    // `a && b` joins on a `bool` φ: each way in branches for itself.
    if opts.mir_fold && p.run(func, "thread_bool_phis", crate::mir::thread_bool_phis) > 0 {
        check_after(func, "thread_bool_phis");
    }
    // A loop that pushes each byte until one stops it: a scan for the
    // stop (which `byte_scan` takes next) and one copy of the run.
    let mut rewrote = 0;
    if opts.mir_loop {
        rewrote += p.run(func, "copy_until", crate::mir::copy_until);
        if rewrote > 0 {
            check_after(func, "copy_until");
        }
    }
    // Early-exit byte loops skip 64 no-op iterations at a time. Their
    // range setup is invariant in any outer loop: hoist it.
    if opts.mir_loop {
        let scans = p.run(func, "byte_scan", crate::mir::byte_scan);
        if scans > 0 {
            loop_opts(func, p);
            check_after(func, "byte_scan");
        }
        rewrote += scans;
    }
    // Counted copy and fill loops run as one call.
    if opts.mir_loop {
        let bulk = p.run(func, "bulk_push", crate::mir::bulk_push);
        if bulk > 0 {
            check_after(func, "bulk_push");
        }
        rewrote += bulk;
    }
    // Counted map and reduce loops run 8 lanes at a time in one op.
    if opts.mir_loop {
        let vec = p.run(func, "vec_loops", crate::mir::vec_loops);
        if vec > 0 {
            check_after(func, "vec_loops");
        }
        rewrote += vec;
    }
    // The loop rewrites guard their fast paths with range tests on what
    // they know (`0 >= 0`, `n <= n - 0`) and leave new preheaders between
    // a `bool` join and the loop it enters: fold those and thread the
    // joins again.
    if rewrote > 0 && opts.mir_fold {
        late_cleanup(func, p);
    }
    // A small join that only picks a number (`if x > n { x = n }`) computes
    // both arms and picks with a select, which native code emits as a
    // conditional move. Last, so the loop rewrites above still see the
    // branches they match.
    if opts.mir_fold && p.run(func, "form_selects", crate::mir::form_selects) > 0 {
        check_after(func, "form_selects");
    }
    // Hints only: forward scans of pointer arrays prefetch ahead.
    if opts.mir_loop {
        p.run(func, "mark_prefetch_scans", crate::mir::mark_prefetch_scans);
        check_after(func, "mark_prefetch_scans");
    }
}

/// What a rewrite late in [`optimize_mir`] leaves to fold: constant
/// compares and the branches on them, identities, and `bool` joins.
fn late_cleanup(func: &mut crate::mir::MirFunc, p: &mut Passes) {
    p.run(func, "sccp", crate::mir::sccp);
    check_after(func, "sccp");
    p.run(func, "instcombine", crate::mir::instcombine);
    check_after(func, "instcombine");
    if p.run(func, "thread_bool_phis", crate::mir::thread_bool_phis) > 0 {
        check_after(func, "thread_bool_phis");
    }
}

/// The initial scalar passes: local CSE, trivial-φ copy
/// forwarding (a loop-carried copy of an invariant reads as invariant),
/// loop-invariant code motion, then CSE again over what moved together.
fn loop_opts(func: &mut crate::mir::MirFunc, p: &mut Passes) {
    let removed = p.run(func, "cse", crate::mir::cse);
    check_after(func, "cse");
    let forwarded = p.run(func, "destprop", crate::mir::destprop);
    check_after(func, "destprop");
    let moved = p.run(func, "licm", crate::mir::licm);
    check_after(func, "licm");
    if removed > 0 || forwarded > 0 || moved > 0 {
        p.run(func, "cse", crate::mir::cse);
        check_after(func, "cse");
    }
}

/// The variable that turns the MIR verifier on in any build.
pub const MIR_VERIFY_ENV: &str = "COIL_MIR_VERIFY";

/// `COIL_MIR_VERIFY` is set (to anything but nothing or `0`): every body is
/// verified as lowered and after each pass, in release builds too. A pass
/// that breaks SSA there shows as a hang or a wrong value at best (#2422).
pub(crate) fn verify_asked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| asks(std::env::var_os(MIR_VERIFY_ENV).as_deref()))
}

/// Whether a `COIL_MIR_VERIFY` value turns the verifier on.
fn asks(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Debug builds, and any build under `COIL_MIR_VERIFY`, verify the MIR
/// after each pass, so a pass that breaks SSA is named where it does
/// instead of surfacing as a bad emit (#1869).
pub(super) fn check_after(func: &crate::mir::MirFunc, pass: &str) {
    if cfg!(debug_assertions) || verify_asked() {
        verify_or_panic(func, pass);
    }
}

/// Verify a body after the count insertion ([`crate::mir::rc_insert::insert_rc_all`]),
/// using dominance so block order does not constrain inserted edges.
pub(super) fn check_after_rc(func: &crate::mir::MirFunc) {
    if (cfg!(debug_assertions) || verify_asked())
        && let Err(e) = func.verify_dominance()
    {
        panic!("MIR verify failed after insert_rc in {}: {e}", func.name);
    }
}

/// Under `COIL_MIR_VERIFY`, verify a body as an engine gets it from
/// lowering, before any pass: what `-O0` and the interpreter run.
pub(super) fn check_lowered(func: &crate::mir::MirFunc) {
    if verify_asked() {
        verify_or_panic(func, "lowering");
    }
}

fn verify_or_panic(func: &crate::mir::MirFunc, pass: &str) {
    if let Err(e) = func.verify().and_then(|()| func.verify_dominance()) {
        panic!("MIR verify failed after {pass} in {}: {e}", func.name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn the_variable_is_off_when_unset_empty_or_zero() {
        assert!(!asks(None));
        assert!(!asks(Some(OsStr::new(""))));
        assert!(!asks(Some(OsStr::new("0"))));
        assert!(asks(Some(OsStr::new("1"))));
        assert!(asks(Some(OsStr::new("on"))));
    }

    /// The header's value defined a second time: what LICM did in #2422.
    #[test]
    #[should_panic(expected = "MIR verify failed after licm in twice: value v2 defined twice")]
    fn a_violation_panics_with_the_pass_and_the_function() {
        let src = "func @twice(v0: f64, v1: f64) -> f64 {\nbb0:\n    v2 = fmul v0, v1\n    return v2\n}\n";
        let mut func = crate::mir::parse_func(src).expect(src);
        let again = func.blocks[0].insts[0].clone();
        func.blocks[0].insts.push(again);
        verify_or_panic(&func, "licm");
    }
}

//! What a panic report shows for each site a program may panic at, from
//! its debug tables: a package renders them as it is made and its runtime
//! puts them together (docs/internals/coil-runtime-aot.md).

use crate::ProgramDebug;
use crate::rt_layout::NativeSite;

/// A program's debug tables, as panic reports read them.
struct Locator<'a> {
    debug: &'a ProgramDebug,
}

impl Locator<'_> {
    /// The name of the function whose body holds `ip`.
    fn fn_symbol_at(&self, ip: usize) -> Option<&str> {
        let syms = &self.debug.fn_symbols;
        let i = syms.partition_point(|s| s.body_id as usize <= ip);
        (i > 0).then(|| syms[i - 1].name.as_str())
    }

    /// `path:line:col` of `loc`.
    fn location(&self, loc: crate::DebugLoc) -> Option<String> {
        self.debug.location(loc)
    }

    /// The frames of a function `name` at `loc`, innermost first: one per
    /// inline scope `loc` is in (the callee inlining spliced in, at its
    /// line), then `name` at the call that scope replaced (#2578). A cold
    /// helper partial inlining cut out of a function shows as that
    /// function; `cold` is the function the frame inside this one was
    /// such a helper of, which this frame's innermost one then is too (the
    /// helper's call), and is not shown again. Returns what `cold` is for
    /// the next frame.
    fn frames_at<'n>(&self, name: &'n str, loc: Option<crate::DebugLoc>, cold: Option<&str>, lines: &mut Vec<String>) -> Option<&'n str> {
        let line = |name: &str, loc: Option<String>| match loc {
            Some(loc) => format!("  in {name} at {loc}"),
            None => format!("  in {name}"),
        };
        let shown = crate::cold_helper_of(name);
        let own = crate::source_fn_name(shown.unwrap_or(name));
        let (inlined, at) = match loc {
            Some(loc) => self.debug.inline_frames(loc),
            None => (Vec::new(), crate::DebugLoc::unknown()),
        };
        let mut frames: Vec<(&str, Option<crate::DebugLoc>)> = inlined;
        frames.push((own, loc.map(|_| at)));
        if cold.is_some_and(|c| frames.first().is_some_and(|(f, _)| *f == c)) {
            frames.remove(0);
        }
        for (f, at) in frames {
            let at = at.and_then(|l| self.location(l));
            // A clone at a type its module does not know is a stub that
            // calls the shared body: no line, and the same function as the
            // frame inside it, which stands for the call (#2867).
            // Only after a located frame: without debug lines (`-g0`) every
            // frame has none, and a recursion's repeats stay frames.
            if at.is_none() && lines.last().is_some_and(|l: &String| l.strip_prefix("  in ").is_some_and(|r| r.starts_with(&format!("{f} at ")))) {
                continue;
            }
            lines.push(line(f, at));
        }
        shown.map(crate::source_fn_name)
    }
}

/// What a panic report shows for a native site ([`native_site_report`]).
#[derive(Default)]
pub struct SiteReport {
    /// Its `path:line:col`.
    pub loc: Option<String>,
    /// Its backtrace lines (`  in name at loc`, one per inline scope too).
    /// A loop worker's last one has [`SiteReport::CALLER`] for the name.
    pub lines: Vec<String>,
    /// The frame is an auto-par loop's body: its lines take the place of
    /// those of the next frame that is not one, under that one's name.
    pub worker: bool,
    /// The frame is a recursive fork-join worker's, shown as it stands.
    pub fork: bool,
    /// The function is a cold helper cut out of the one its lines name,
    /// whose own frame comes next.
    pub cold: bool,
}

impl SiteReport {
    /// Stands for the name of the function a loop is written in.
    pub const CALLER: char = '\u{1}';
}

/// What a panic report shows for native site `site`: nothing for the native
/// start, which is no function of the program, and for the functions
/// auto-par makes that a backtrace leaves out. An executable on the runtime
/// written in Coil renders them when it is packaged, and puts them together
/// as `Locator::backtrace` does (docs/internals/coil-runtime-aot.md).
pub fn native_site_report(debug: &ProgramDebug, site: NativeSite) -> SiteReport {
    let at = Locator { debug };
    let name = at.fn_symbol_at(site.body_id as usize).unwrap_or("<unknown>");
    let mut r = SiteReport::default();
    if crate::hidden_frame(name) {
        return r;
    }
    r.loc = at.location(site.loc);
    let loc = r.loc.as_ref().map(|_| site.loc);
    if let Some(stands_for) = crate::par_fork_fn(name) {
        r.fork = true;
        if loc.is_some() {
            r.cold = at.frames_at(stands_for, loc, None, &mut r.lines).is_some();
        }
        return r;
    }
    match crate::par_loop_fn(name) {
        Some(crate::ParLoopFn::Fork) => {}
        Some(crate::ParLoopFn::Worker) => {
            r.worker = true;
            let caller = SiteReport::CALLER.to_string();
            at.frames_at(&caller, loc, None, &mut r.lines);
        }
        None => r.cold = at.frames_at(name, loc, None, &mut r.lines).is_some(),
    }
    r
}

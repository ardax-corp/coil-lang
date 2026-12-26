//! The bodies of a compile: what each function lowered to, and how the rest
//! of the compiler names it.

use rustc_hash::FxHashMap as HashMap;

/// A body's entry, as MIR calls name it. A label can be reserved before its
/// body compiles, so a method can call one defined later in its `impl`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Label(pub u32);

/// One compiled body.
#[derive(Clone, Debug)]
pub struct Body {
    /// Fully-qualified / overload key used by the compiler.
    pub name: String,
    pub entry: Option<Label>,
    /// What the body lowered to.
    pub mir: Option<Box<crate::mir::MirFunc>>,
    /// Why it did not lower (`--opt-stats`).
    pub mir_why: Option<String>,
    /// `#[no_alloc]`: the function's location, where its check reports.
    pub no_alloc: Option<common::DebugLoc>,
}

/// The bodies compiled so far. Each takes a position as it starts; the
/// position names it until finalize turns it into its entry label.
#[derive(Clone)]
pub struct BodyTable {
    position: usize,
    next_label: u32,
    entry_at: HashMap<usize, Label>,
    bodies: Vec<Body>,
}

impl Default for BodyTable {
    fn default() -> Self {
        Self { position: Self::START, next_label: 0, entry_at: HashMap::default(), bodies: Vec::new() }
    }
}

impl BodyTable {
    /// Position 0 names nothing.
    const START: usize = 1;

    pub fn new() -> Self {
        Self::default()
    }

    /// Whether no body has taken a position yet.
    pub fn is_fresh(&self) -> bool {
        self.position == Self::START
    }

    pub fn position(&self) -> usize {
        self.position
    }

    /// End the body at the current position: the next one gets a new one.
    pub fn advance(&mut self) {
        self.position += 1;
    }

    pub fn fresh_label(&mut self) -> Label {
        let label = Label(self.next_label);
        self.next_label += 1;
        label
    }

    /// Give the current position a new entry label.
    pub fn bind_fresh_entry(&mut self) -> Label {
        let label = self.fresh_label();
        self.bind_reserved_entry(label);
        label
    }

    /// Give the current position a label [`Self::fresh_label`] reserved.
    pub fn bind_reserved_entry(&mut self, label: Label) {
        self.entry_at.insert(self.position, label);
    }

    pub fn entry_label_for_offset(&self, position: usize) -> Option<Label> {
        self.entry_at.get(&position).copied()
    }

    pub fn record(&mut self, name: impl Into<String>, entry: Option<Label>) {
        self.bodies.push(Body { name: name.into(), entry, mir: None, mir_why: None, no_alloc: None });
    }

    /// Attach the MIR of the last recorded body.
    pub fn set_last_mir(&mut self, func: crate::mir::MirFunc) {
        if let Some(body) = self.bodies.last_mut() {
            body.mir = Some(Box::new(func));
        }
    }

    /// Record why the last recorded body did not lower.
    pub fn set_last_no_alloc(&mut self, loc: common::DebugLoc) {
        if let Some(body) = self.bodies.last_mut() {
            body.no_alloc = Some(loc);
        }
    }

    pub fn set_last_mir_why(&mut self, why: String) {
        if let Some(body) = self.bodies.last_mut() {
            body.mir_why = Some(why);
        }
    }

    /// Mark the body entered at `entry` as having the two-word twin at
    /// `twin` ([`crate::mir::MirFunc::pair_twin`]).
    /// `false`, changing nothing, when the twin has no MIR returning two
    /// words.
    pub fn set_pair_twin(&mut self, entry: Label, twin: Label) -> bool {
        let two = self.bodies.iter().rev().find(|b| b.entry == Some(twin)).and_then(|b| b.mir.as_ref()).is_some_and(|m| m.ret_hi_ty.is_some());
        if !two {
            return false;
        }
        if let Some(mir) = self.bodies.iter_mut().rev().find(|b| b.entry == Some(entry)).and_then(|b| b.mir.as_mut()) {
            mir.pair_twin = Some(twin);
            return true;
        }
        false
    }

    pub(crate) fn install_hooks(&mut self, hooks: &crate::strategy::Overrides) -> Result<(), String> {
        for (hook, name) in hooks {
            self.install_hook(hook, name, true)?;
        }
        let supplied = |target: &str| hooks.iter().any(|(hook, _)| *hook == target);
        let [_, _, alloc, last, _] = crate::macros::memory_hooks(crate::mir::native_memory());
        // The default alloc consumes the cursor directly, before the slab
        // ever sees a request. Route it through Heap::alloc when the user
        // owns that cursor, unless they also supplied the inline path.
        if supplied("mem::slab::take_young") && !supplied(alloc) {
            self.install_hook(alloc, "mem_rc::runtime_alloc", false)?;
        }
        // Counting's last and tree link dead slots directly. Use the same
        // runtime release as Arena so every eligible slot visits free_young.
        // Only last enters tree, so this also covers recursive releases.
        if supplied("mem::slab::free_young") && last == "mem_rc::last" {
            self.install_hook(last, "mem_arena::last", false)?;
        }
        Ok(())
    }

    fn install_hook(&mut self, hook: &str, name: &str, user: bool) -> Result<(), String> {
        let find = |key: &str| self.bodies.iter().position(|f| f.name == key)
            .ok_or_else(|| format!("missing allocator hook body `{key}`"));
        let src = find(name)?;
        let dst = find(hook)?;
        let mut mir = self.bodies[src].mir.clone().ok_or_else(|| format!("cannot lower allocator hook `{name}`"))?;
        if user {
            crate::strategy::check_hook(&mir, hook)?;
        }
        mir.name = hook.to_owned();
        self.bodies[dst].mir = Some(mir);
        Ok(())
    }

    pub fn funcs(&self) -> &[Body] {
        &self.bodies
    }

    /// After capability checks and linking, the capture owns the MIR.
    /// Keep names and entry labels for symbol and offset resolution.
    pub fn take_mir(&mut self) -> impl Iterator<Item = (&str, Option<Label>, crate::mir::MirFunc)> {
        self.bodies.iter_mut().filter_map(|f| Some((f.name.as_str(), f.entry, *f.mir.take()?)))
    }

    pub fn retain_funcs(&mut self, mut keep: impl FnMut(&Body) -> bool) {
        self.bodies.retain(|body| keep(body));
    }
}

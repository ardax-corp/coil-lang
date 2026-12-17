//! The counting strategy (`mem::rc::Counting`, the default; memory
//! strategies step 3d): what reference counts keep beyond the object
//! headers. Its inline paths are Coil hooks native code emits
//! (`compiler/src/prelude/mem_rc.coil`); its slow paths are here: the
//! release of a last owner and of what it owned ([`rc`]), and the cycle
//! collector ([`cycles`]). The slab allocator they free into is shared by
//! every strategy and stays in the core heap.

pub(crate) mod collector;
pub(super) mod cycles;
pub(super) mod rc;
mod slots;
#[cfg(not(target_arch = "wasm32"))]
mod spill;

use super::Object;

/// The counting strategy's state in a heap ([`super::Heap::counting`]).
pub(crate) struct CountingState {
    /// Reference counts are kept (always, but in tests that turn them off,
    /// [`super::Heap::set_rc_counting`]).
    pub(crate) on: bool,
    /// A count that reaches zero frees its object
    /// ([`super::Heap::set_rc_frees`]).
    pub(crate) frees: bool,
    /// Objects a host-side diff ([`super::Heap::rc_after`]) took to count
    /// zero: released at the next `RcDec`, once the code has counted what
    /// the host handed back (a popped element). A collection drops the list
    /// (the sweep frees what is still unowned; a minor moves objects).
    pub(crate) pending: std::cell::RefCell<Vec<u64>>,
    /// The release worklist, kept so a release allocates nothing.
    pub(crate) stack: Vec<Object>,
    /// Objects whose count reached zero with their `drop` still owed
    /// (reference-count plan step 7): roots until the runtime runs it
    /// ([`super::Heap::take_rc_due`]) and releases them.
    pub(crate) due: Vec<u64>,
    /// What the program's statics still hold as it ends: owned for the
    /// program's life, so the leak report leaves them out
    /// ([`super::Heap::rc_leaks_exempt`]).
    pub(crate) leak_exempt: std::collections::HashSet<u64>,
    /// The class type ids whose objects can close a reference cycle, a
    /// bitset ([`super::Heap::register_cyclic_type`]): the cycle
    /// collector's starts.
    pub(crate) cyclic_types: Vec<u64>,
    /// Cycle collections run ([`super::Heap::cycle_runs`]).
    pub(crate) cycle_runs: u64,
    /// Only resource objects are counted (the arena, memory strategies step
    /// 4a): every other object is born with the immortal count
    /// ([`super::Heap::born_uncounted`]).
    pub(crate) resources_only: bool,
    /// The header word an object of a kind that is never a resource (a
    /// string, an array, an enum, a closure) is born with: its count 0, or
    /// the immortal count under [`Self::resources_only`]. A load in place of
    /// a constant, so a strategy that counts every object pays no test.
    pub(crate) born_header: u64,
}

impl Default for CountingState {
    fn default() -> Self {
        Self {
            on: true,
            frees: true,
            pending: std::cell::RefCell::new(Vec::new()),
            stack: Vec::new(),
            due: Vec::new(),
            leak_exempt: std::collections::HashSet::new(),
            cyclic_types: Vec::new(),
            cycle_runs: 0,
            resources_only: false,
            born_header: 0,
        }
    }
}

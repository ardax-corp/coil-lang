//! The heap: slab-allocated objects with reference counts, string
//! interning, and the cycle collector's state. Objects do not move.

use std::alloc::Layout;
use std::collections::HashMap;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use common::{promise, unlikely};

use super::slab::Slab;
use super::AddrHashBuilder;

const GC_NEXT_THRESHOLD: usize = 1024 * 1024;
const GC_GROWTH_FACTOR: usize = 2;
/// Unmarked objects considered at one alloc safepoint during lazy sweep.
pub const GC_SWEEP_QUANTUM: usize = 128;

/// The GC side lists ([`Heap::weaks`], [`Heap::finalizable`]).
#[derive(Clone, Copy)]
pub(super) enum SideList {
    Weak,
    Finalizable,
}

// Owner write check (debug / rc-check only): see
// `docs/internals/shared-heap-guard.md`.
#[cfg(any(debug_assertions, feature = "rc-check"))]
thread_local! {
    /// The id of the published heap whose job this thread is running, or 0
    /// when it runs none or the heap is not published. While non-zero,
    /// every [`GcData::as_mut`] on this thread must target an object no
    /// other published heap owns.
    static WRITE_OWNER: Cell<super::HeapId> = const { Cell::new(0) };
}

/// While alive, this thread runs one reactor job on `heap`: it may write
/// only objects of its own heap, never one another thread's heap owns,
/// which it shares and must copy first. Dropping it restores the enclosing
/// job's rule (a join that help-steals nests jobs on one thread).
/// Zero-sized and a no-op unless `debug_assertions` or the `rc-check`
/// feature is on.
#[must_use]
pub struct OwnerWriteScope {
    #[cfg(any(debug_assertions, feature = "rc-check"))]
    prev: super::HeapId,
}

impl OwnerWriteScope {
    /// Enter a job on `heap`, the job runtime's own heap.
    #[inline]
    pub fn enter(heap: &Heap) -> Self {
        #[cfg(any(debug_assertions, feature = "rc-check"))]
        return Self::set(heap.heap_id());
        #[cfg(not(any(debug_assertions, feature = "rc-check")))]
        {
            let _ = heap;
            Self {}
        }
    }

    /// Lift the check until dropped: a join that help-steals runs the
    /// stolen job (and the reset of its helper runtime's own heap) on this
    /// thread.
    #[inline]
    pub fn unchecked() -> Self {
        #[cfg(any(debug_assertions, feature = "rc-check"))]
        return Self::set(0);
        #[cfg(not(any(debug_assertions, feature = "rc-check")))]
        Self {}
    }

    #[cfg(any(debug_assertions, feature = "rc-check"))]
    fn set(owner: super::HeapId) -> Self {
        Self { prev: WRITE_OWNER.with(|g| g.replace(owner)) }
    }
}

#[cfg(any(debug_assertions, feature = "rc-check"))]
impl Drop for OwnerWriteScope {
    fn drop(&mut self) {
        let _ = WRITE_OWNER.try_with(|g| g.set(self.prev));
    }
}

/// A job wrote an object another thread's heap owns: a value that crossed
/// threads by pointer was written without its copy (`cow_unique`). A
/// worker's Rust panic is caught and turned into a failed join, which would
/// hide this, so outside the crate's own unit tests the process aborts.
#[cfg(any(debug_assertions, feature = "rc-check"))]
#[cold]
#[inline(never)]
fn owner_write_violation(addr: u64, owner: super::HeapId, writer: super::HeapId) -> ! {
    let msg = format!(
        "owner write check: a job on heap {writer} wrote object {addr:#x} of \
         heap {owner}; see docs/internals/shared-heap-guard.md"
    );
    if cfg!(test) {
        panic!("{msg}");
    }
    eprintln!("{msg}");
    std::process::abort()
}

/// The heap's allocation counters and the gate of native code's inline
/// allocation, boxed so native code updates them in place
/// ([`InlineLayout`]).
#[repr(C)]
#[derive(Debug, Default)]
pub struct HeapCounts {
    /// Non-zero while a nursery object may be bump-allocated inline: the
    /// conditions [`Heap::alloc`] checks before it allocates young that do
    /// not depend on the object ([`Heap::sync_inline_gate`]).
    pub inline_gate: u64,
    /// [`Heap::finalizer_types`]: its words' address and count, so inline
    /// code leaves an instance whose type has a `drop` to the helper.
    pub fin_words: u64,
    pub fin_len: u64,
    pub alloc_bytes: usize,
    // The strategy reads and writes whole words on wasm32 as well.
    #[cfg(target_pointer_width = "32")]
    alloc_high: u32,
    /// Live object count (alloc +1, sweep/dealloc −1). Not a membership set.
    pub live_count: usize,
    #[cfg(target_pointer_width = "32")]
    live_high: u32,
}

/// `$body` with `$r` bound to `$obj`'s handle, whatever its kind.
macro_rules! each_kind {
    ($obj:expr, $r:ident => $body:expr) => {
        match $obj {
            Object::String($r) => $body,
            Object::Instance($r) => $body,
            Object::Enum($r) => $body,
            Object::Library($r) => $body,
            Object::Array($r) => $body,
            Object::Coroutine($r) => $body,
            Object::Root($r) => $body,
            Object::Weak($r) => $body,
            Object::Fn($r) => $body,
            Object::Stream($r) => $body,
            Object::Thread($r) => $body,
            Object::Sender($r) => $body,
            Object::Receiver($r) => $body,
            Object::Mutex($r) => $body,
            Object::RwLock($r) => $body,
        }
    };
}

/// How far the slab's resident bytes may run past twice the live bytes
/// before empty chunks go back to the OS ([`Heap::release_chunks_if_due`]).
pub const RELEASE_SLACK: usize = 32 << 20;

// Snapshot for mem::slab::adoptable. No heap pointers or borrow guards
// cross the call. The two capabilities precede nine blockers and live bytes.
#[repr(C)]
struct AdoptionFacts {
    shares: u64,
    frees: u64,
    xlive: u64,
    remote: u64,
    young: u64,
    active_bumps: u64,
    weak: u64,
    finalizable: u64,
    due: u64,
    pending: u64,
    exempt: u64,
    live_bytes: u64,
}

const _: () = assert!(std::mem::size_of::<AdoptionFacts>() == 12 * 8);

impl AdoptionFacts {
    fn eligible(&self, resident: usize) -> bool {
        // SAFETY: a live, read-only snapshot of twelve fixed-width words.
        unsafe {
            crate::native::bootstrap::adoptable(
                std::ptr::null(), std::ptr::from_ref(self) as u64, resident as u64,
            ) == 1
        }
    }
}

/// Objects one release frees before it checks whether empty chunks are
/// due back to the OS ([`Heap::release_chunks_if_due`]).
pub(crate) const RELEASE_CHECK_FREES: usize = 4096;

/// Unit enum tags below this are found without a lock
/// ([`Heap::immortal_unit_enum`]).
pub const UNIT_ENUM_FAST: usize = 64;

// Host-only metadata. Neither of the native inline / tail tables
// may authorize recycling an independently allocated field buffer.
struct ClassLayout(u64);

impl ClassLayout {
    // Thirteen field operations and both terminal actions occupy at
    // most 60 bits. A checked plan starts with the first pointer's
    // one-based field number, so it already encodes the scalar prefix.
    // The high nibble stores the exact validated width, or zero on
    // prefix-only entries. Class lengths fit in u32.
    const WIDTH_SHIFT: u32 = 60;

    fn new(index: usize, row: &[u8]) -> Self {
        let plan = Heap::instance_disposal_plan(index, row);
        if plan != 0 {
            debug_assert_eq!(plan >> 60, 0);
            Self(((row.len() as u64) << Self::WIDTH_SHIFT) | plan)
        } else {
            Self(row.iter().take_while(|&&k| matches!(k, common::WORD_SCALAR | common::WORD_BYTE)).count() as u64)
        }
    }

    fn scalar_prefix(&self) -> usize {
        if self.0 >> Self::WIDTH_SHIFT != 0 { (self.0 as usize & 15) - 1 } else { self.0 as usize }
    }

    fn disposal_plan(&self, width: usize) -> u64 {
        if width != 0 && self.0 >> Self::WIDTH_SHIFT == width as u64 {
            self.0 & ((1 << Self::WIDTH_SHIFT) - 1)
        } else {
            0
        }
    }
}

enum InternCandidate<'a> {
    Owned(String),
    Borrowed(&'a str),
    Managed(RefString),
}

/// Managed heap. Objects are linked in an intrusive list for traversal.
/// `Gc<T>` handles are copyable; the runtime controls when objects become unreachable.
pub struct Heap {
    /// The counting strategy's state ([`counting::CountingState`]): its
    /// switches, release worklists, `drop`s due and cycle starts.
    pub(crate) counting: counting::CountingState,
    counts: Box<HeapCounts>,
    gc_next_threshold: usize,
    /// Run the cycle collector on allocation pressure ([`Self::cycles_due`]);
    /// off, only an explicit collection runs it (an embedding host that
    /// collects between frames).
    auto_cycles: bool,
    /// A `#[realtime]` call is running on this heap's thread
    /// ([`crate::realtime`]): native code allocates through the runtime, so
    /// [`Self::runtime_allocs`] sees every object, and auto-par runs inline.
    watch: bool,
    /// Objects allocated through [`Self::alloc`] (native code's inline
    /// allocation is not counted; it is closed while [`Self::watch`]).
    runtime_allocs: u64,
    /// Array storage grown ([`Self::account_resize`]).
    array_grows: u64,
    /// The program's strategy's entries, compiled from Coil: its `alloc`,
    /// which the runtime's young allocations take their slots from
    /// (`docs/internals/memory-in-coil.md`, step 7b), and the slab's
    /// nursery `refill` (step 9a); and the context they run on (a
    /// [`crate::native::NativeCtx`]'s words: its counters and cursors are
    /// this heap's). Empty without native code.
    strategy: crate::native::StrategyTable,
    strategy_ctx: Box<[u64]>,
    /// The live and resident bytes at the last release of empty chunks
    /// ([`Self::release_chunks_if_due`]).
    release_live: usize,
    release_resident: usize,
    /// Most bytes the heap may hold ([`Self::set_byte_cap`]); `usize::MAX`
    /// when unlimited. The collection threshold never exceeds it, so an
    /// allocation past it reaches a safepoint.
    byte_cap: usize,
    host_cap: usize,
    options: common::MemoryOptions,
    strings: Table<()>,
    slab: Slab,
    /// Per class `type_id`: field word kinds from static types
    /// (`common::WORD_*`). Missing rows / fields are unknown.
    class_kinds: std::sync::Arc<Vec<Box<[u8]>>>,
    /// Per row of [`Self::class_kinds`]: leading scalar count and the
    /// validated owner schedule for a plain out-of-line instance.
    class_layout: Vec<ClassLayout>,
    /// Per row of [`Self::class_kinds`]: its packed word kinds when every
    /// field's kind is known, it fits an inline store and the class has no
    /// `drop`, else `0`. A strategy's Coil release reads it through
    /// [`Self::class_plain_at`] and [`Self::class_plain_len`]
    /// (`common::memory_layout::HEAP_CLASS_PLAIN`).
    class_plain: Vec<u32>,
    class_plain_at: u64,
    class_plain_len: u64,
    // Same index and length as class_plain. Old hooks never see a wide plan.
    class_wide: Vec<u32>,
    class_wide_at: u64,
    /// Every `Weak` object, so [`Self::clear_dead_weaks`] visits the weaks
    /// instead of the heap (#1870). A superset: entries a sweep freed or a
    /// slot reuse replaced drop out when it next runs.
    weaks: Vec<u64>,
    /// Class / enum `type_id`s with a `drop` (the runtime's finalizer registry),
    /// one bit per id: every allocation asks while any is registered.
    finalizer_types: Vec<u64>,
    /// The [`Self::finalizer_types`] whose `drop` keeps nothing of `self`
    /// (the compiler's escape facts): an early free may run it at the free.
    early_drop_types: Vec<u64>,
    /// Class `type_id`s declared `shared class`, one bit per id: never
    /// copied by copy-on-write ([`Self::never_copied`]).
    identity_types: Vec<u64>,
    /// Objects [`Self::cow_unique`] copied.
    cow_copies: u64,
    /// Objects `Cow` shared.
    cow_shares: u64,
    /// `--cow-report`: copies by native site.
    cow_sites: Option<std::collections::HashMap<u32, u64>>,
    /// Every object of a [`Self::finalizer_types`] type, a superset pruned
    /// by [`Self::unmarked_finalizable`] like [`Self::weaks`].
    finalizable: Vec<u64>,
    /// Immortal arity-0 enum singletons keyed by tag (never swept).
    immortal_enums: HashMap<u32, Object, AddrHashBuilder>,
    /// [`Self::immortal_unit_enum`]'s objects of the low tags, by tag (`0`:
    /// none yet).
    unit_enums: [AtomicU64; UNIT_ENUM_FAST],
    /// A slot [`Self::rc_take_slot`] emptied, offered to the next
    /// allocation, which takes it when its layout and generation are these
    /// and gives it back otherwise (`0`: none).
    reuse: (u64, Layout, bool),
    /// Shared function values that capture and fill nothing, by entry,
    /// arity and rest flag ([`Self::immortal_plain_fn`]), never swept.
    immortal_fns: HashMap<u64, Object, AddrHashBuilder>,
    /// What the last [`Self::free_early`] gave back.
    early_freed: Vec<u64>,
    /// Scratch of a deep [`Heap::free_early`] walk (found, mark work,
    /// children), kept so a free does not allocate.
    early_scratch: (Vec<Object>, Vec<Object>, Vec<u64>),
    /// [`Self::free_early`] freed something: a dead frame word or a dead
    /// object may now point at a freed or reused slot, so a typed handle
    /// is looked up before it is marked ([`Self::early_freed_slot`]).
    freed_early: bool,
    /// The program's memory strategy ([`Self::set_memory`]).
    memory: common::MemoryStrategy,
    /// Non-zero while native code may free a string inline when its count
    /// reaches zero ([`super::string_free`]): counts are kept and free,
    /// inline allocation's gate is open, and no host-side zero waits in
    /// [`Self::rc_pending`] for the next runtime `RcDec`
    /// ([`Self::sync_free_gate`]).
    free_gate: Cell<u8>,
    /// Allocate movable kinds in the nursery ([`Self::set_nursery`]).
    nursery: bool,
    /// CString arena for the current FFI invoke (reset after each call).
    ffi_strings: Vec<std::ffi::CString>,
    /// The published chunk span's `[lo, hi)` ([`super::published_span`]),
    /// for native code's test of a word outside this heap's own span
    /// ([`HEAP_PUBLISHED_SPAN_OFFSET`]).
    published_span: *const u64,
    /// Published for threads that share objects ([`Self::publish_for_threads`]):
    /// its unit variants come from the frozen arena, so a value that names
    /// one can be shared without tying this heap's life to it.
    immortals_in_arena: bool,
    /// The program's main heap ([`Self::set_lives_for_program`]): it
    /// outlives every thread the program joins, so its constants can cross
    /// to them by pointer ([`Self::constant_for_threads`]).
    lives_for_program: bool,
    /// Chunks taken over from job heaps ([`Self::absorb`]) since empty
    /// ones last went back to the stock.
    adopted_chunks: usize,
}

/// A runtime's own heap.
#[derive(Default)]
pub struct HeapSlot {
    owned: Heap,
}

impl Default for Heap {
    fn default() -> Self {
        let mut heap = Self {
            counts: Box::default(),
            gc_next_threshold: GC_NEXT_THRESHOLD,
            auto_cycles: true,
            watch: false,
            runtime_allocs: 0,
            array_grows: 0,
            strategy: crate::native::StrategyTable::default(),
            strategy_ctx: Box::default(),
            release_live: 0,
            release_resident: 0,
            counting: counting::CountingState::default(),
            byte_cap: usize::MAX,
            host_cap: usize::MAX,
            options: Default::default(),
            strings: Table::default(),
            slab: Slab::new(),
            class_kinds: std::sync::Arc::default(),
            class_layout: Vec::new(),
            class_plain: Vec::new(),
            class_plain_at: 0,
            class_plain_len: 0,
            class_wide: Vec::new(),
            class_wide_at: 0,
            weaks: Vec::new(),
            finalizer_types: Vec::new(),
            early_drop_types: Vec::new(),
            identity_types: Vec::new(),
            cow_copies: 0,
            cow_shares: 0,
            cow_sites: None,
            finalizable: Vec::new(),
            immortal_enums: HashMap::default(),
            unit_enums: [const { AtomicU64::new(0) }; UNIT_ENUM_FAST],
            reuse: (0, Layout::new::<u8>(), false),
            immortal_fns: HashMap::default(),
            early_freed: Vec::new(),
            early_scratch: (Vec::new(), Vec::new(), Vec::new()),
            freed_early: false,
            memory: common::MemoryStrategy::Counting,
            free_gate: Cell::new(0),
            nursery: false,
            ffi_strings: Vec::new(),
            published_span: super::published_span(),
            immortals_in_arena: false,
            lives_for_program: false,
            adopted_chunks: 0,
        };
        inline::make_inline_classes(&mut heap.slab);
        heap
    }
}


impl HeapSlot {
    pub fn get(&self) -> &Heap {
        &self.owned
    }

    pub fn get_mut(&mut self) -> &mut Heap {
        &mut self.owned
    }

    pub fn owned_mut(&mut self) -> &mut Heap {
        &mut self.owned
    }

    pub fn owned_ptr(&mut self) -> *mut Heap {
        &mut self.owned
    }
}

impl std::ops::Deref for HeapSlot {
    type Target = Heap;
    fn deref(&self) -> &Heap {
        self.get()
    }
}

impl std::ops::DerefMut for HeapSlot {
    fn deref_mut(&mut self) -> &mut Heap {
        self.get_mut()
    }
}

impl Heap {
    /// Drop interned C strings from the last FFI invoke.
    pub fn reset_ffi_strings(&mut self) {
        self.ffi_strings.clear();
    }

    /// Number of live interned CString boxes (tests; leak detector).
    pub fn ffi_string_live_count(&self) -> usize {
        self.ffi_strings.len()
    }

    /// Intern bytes as a NUL-terminated C string for this invoke.
    /// Errors on an interior NUL.
    pub fn intern_ffi_bytes(
        &mut self,
        bytes: &[u8],
    ) -> Result<*const std::os::raw::c_char, InteriorNul> {
        let s = std::ffi::CString::new(bytes).map_err(|_| InteriorNul)?;
        self.ffi_strings.push(s);
        Ok(self.ffi_strings.last().unwrap().as_ptr())
    }

    /// Look up a heap string and intern it in the FFI arena (no `Box::leak`).
    /// `Ok(None)` if `addr` is not a string. `Err(InteriorNul)` on interior NUL.
    pub fn cstr_from_addr(
        &mut self,
        addr: u64,
    ) -> Result<Option<*const std::os::raw::c_char>, InteriorNul> {
        let bytes = match self.find_object_by_addr(addr) {
            Some(crate::memory::Object::String(gc)) => gc.as_ref().data.as_bytes().to_vec(),
            _ => return Ok(None),
        };
        Ok(Some(self.intern_ffi_bytes(&bytes)?))
    }

    /// Allocates an object and returns its handle. The object is pushed to the
    /// front of the list of allocated objects.
    pub fn alloc<T: GcSized, F>(&mut self, data: T, map: F) -> (Object, Gc<T>)
    where
        F: Fn(Gc<T>) -> Object,
    {
        let out = self.alloc_unlocked(data, map);
        // Its first words gain their owner (reference-count plan step 2).
        if T::HOLDS_REFS && unlikely(self.rc_counting()) {
            self.rc_inc_slots(out.0);
        }
        out
    }

    fn alloc_unlocked<T: GcSized, F>(&mut self, data: T, map: F) -> (Object, Gc<T>)
    where
        F: Fn(Gc<T>) -> Object,
    {
        self.alloc_unlocked_in(data, map, true)
    }

    /// [`Self::alloc_unlocked`]; `may_young: false` puts it in the old space
    /// whatever its kind (an interned string, which the intern table names).
    fn alloc_unlocked_in<T: GcSized, F>(&mut self, data: T, map: F, may_young: bool) -> (Object, Gc<T>)
    where
        F: Fn(Gc<T>) -> Object,
    {
        let layout = data.slot_layout();
        let young = T::NURSERY
            && may_young
            && self.nursery
            && (self.finalizer_types.is_empty()
                || data.finalizer_type_id().is_none_or(|t| !self.has_finalizer(t)));
        // A slot the strategy gave is counted live there.
        let mut counted = false;
        let slot = match self.reuse {
            (0, ..) if young => match self.strategy_young_slot(layout) {
                Some(p) => {
                    counted = true;
                    p
                }
                None => self.slab.alloc_young(layout),
            },
            (0, ..) => self.slab.alloc(layout),
            (addr, l, was_young) if l == layout && was_young == young => {
                self.reuse = (0, layout, false);
                // The placeholder there goes ([`Self::hold_slot`]).
                self.counts.alloc_bytes -= Self::HELD_SLOT_BYTES;
                self.counts.live_count -= 1;
                // SAFETY: a held slot of this layout ([`Self::rc_take_slot`]).
                unsafe { NonNull::new_unchecked(addr as *mut u8) }
            }
            // An offered slot lasts to the next allocation only.
            _ => {
                self.drop_offered_slot();
                if young { self.slab.alloc_young(layout) } else { self.slab.alloc(layout) }
            }
        };
        let header = if T::BORN == Born::Uncounted { self.counting.born_header } else { header_word(0) };
        let (object, content) = Self::init_slot(slot.cast::<GcData<T>>(), data, map, header);
        // SAFETY: the slot is of `layout` and written.
        unsafe { T::settle(slot.cast::<GcData<T>>()) };
        if T::BORN == Born::Decide && unlikely(self.counting.resources_only) {
            self.born_in_arena(object);
        }
        let size = object.size();
        self.counts.alloc_bytes += size;
        self.counts.live_count += usize::from(!counted);
        self.runtime_allocs += 1;
        if young {
            content.header.generation.set(GEN_YOUNG);
            return (object, content);
        }
        match self.side_list_of(object) {
            Some(SideList::Weak) => self.weaks.push(object.addr()),
            Some(SideList::Finalizable) => self.finalizable.push(object.addr()),
            None => {}
        }
        debug_assert!(
            self.find_object_by_addr(object.addr()).is_some(),
            "slab alloc must be findable at {:#x}",
            object.addr()
        );

        (object, content)
    }

    /// Open or close native code's inline nursery allocation
    /// ([`HeapCounts::inline_gate`]): called wherever one of the
    /// object-independent conditions of a young allocation changes.
    pub(crate) fn sync_inline_gate(&mut self) {
        let open = !cfg!(feature = "rc-check") && self.nursery && !self.watch;
        // Only opt a fully bound synchronous program into traced boxes.
        // Legacy code can drain counted boxes outside collection, but its
        // callback-free sweeps cannot release the equivalent traced boxes.
        #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
        let open = open && !(super::capabilities(self.memory).traces
            && self.slab_code().is_some_and(|code| {
                code.synchronous_birth && (!code.reads_drop_fields() || self.scalar_drop_layouts())
            }));
        self.counts.inline_gate = u64::from(open);
        self.sync_free_gate();
    }

    /// Open or close native code's inline string free ([`Self::free_gate`]).
    pub(crate) fn sync_free_gate(&self) {
        let open = self.counts.inline_gate != 0 && self.counting.on && self.counting.frees && self.counting.pending.borrow().is_empty();
        self.free_gate.set(u8::from(open));
    }

    /// Where native code's inline allocation reads and bumps: the
    /// counters and the nursery cursors ([`InlineLayout`]).
    pub fn inline_alloc_ptrs(&mut self) -> (*mut HeapCounts, *mut super::slab::Bump) {
        (std::ptr::from_mut(self.counts.as_mut()), self.slab.bumps_ptr())
    }

    /// The GC side list a fresh object joins, if any.
    #[inline(always)]
    pub(super) fn side_list_of(&self, object: Object) -> Option<SideList> {
        match object {
            Object::Weak(_) => Some(SideList::Weak),
            Object::Instance(_) | Object::Enum(_)
                if !self.finalizer_types.is_empty()
                    && Self::finalizer_type_of(object).is_some_and(|t| self.has_finalizer(t)) =>
            {
                Some(SideList::Finalizable)
            }
            _ => None,
        }
    }

    fn finalizer_type_of(object: Object) -> Option<u32> {
        match object {
            Object::Instance(gc) => Some(gc.as_ref().type_id),
            Object::Enum(gc) => Some(gc.as_ref().type_id),
            _ => None,
        }
    }

    /// Note that `type_id` has a `drop`: its objects join
    /// [`Self::finalizable`], the ones already allocated by one heap walk.
    pub fn register_finalizer_type(&mut self, type_id: u32) {
        if type_id == 0 || self.has_finalizer(type_id) {
            return;
        }
        let word = type_id as usize / 64;
        if self.finalizer_types.len() <= word {
            self.finalizer_types.resize(word + 1, 0);
        }
        self.finalizer_types[word] |= 1 << (type_id % 64);
        self.sync_finalizer_words();
        self.sync_class_plain();
        let existing: Vec<u64> = self
            .objects()
            .filter(|&o| Self::finalizer_type_of(o) == Some(type_id))
            .map(|o| o.addr())
            .collect();
        self.finalizable.extend(existing);
    }

    #[inline(always)]
    pub(crate) fn has_finalizer(&self, type_id: u32) -> bool {
        self.finalizer_types
            .get(type_id as usize / 64)
            .is_some_and(|w| w & (1 << (type_id % 64)) != 0)
    }

    /// Note that `type_id`'s `drop` may run where an object of it is freed
    /// early ([`Self::early_drops`]).
    pub fn register_early_drop_type(&mut self, type_id: u32) {
        let word = type_id as usize / 64;
        if self.early_drop_types.len() <= word {
            self.early_drop_types.resize(word + 1, 0);
        }
        self.early_drop_types[word] |= 1 << (type_id % 64);
    }

    fn early_drop_type(&self, type_id: u32) -> bool {
        self.early_drop_types
            .get(type_id as usize / 64)
            .is_some_and(|w| w & (1 << (type_id % 64)) != 0)
    }

    // Field-reading bodies can be syntactically eligible on a class
    // with other managed fields. Keep its existing allocation route:
    // a non-leaf cannot be admitted by the synchronous sweep.
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    fn scalar_drop_layouts(&self) -> bool {
        !self.finalizer_types.is_empty() && self.finalizer_types.iter().enumerate().all(|(word, &bits)| {
            let mut rest = bits;
            while rest != 0 {
                let ty = (word as u32) * 64 + rest.trailing_zeros();
                let kinds = self.class_field_kinds(ty);
                if kinds.is_empty() || !self.class_leaf(ty, kinds.len()) {
                    return false;
                }
                rest &= rest - 1;
            }
            true
        })
    }

    /// Point [`HeapCounts::fin_words`] at the finalizer type words.
    fn sync_finalizer_words(&mut self) {
        self.counts.fin_words = self.finalizer_types.as_ptr() as u64;
        self.counts.fin_len = self.finalizer_types.len() as u64;
    }

    /// Forget every finalizer type (a runtime reset).
    pub fn clear_finalizer_types(&mut self) {
        self.identity_types.clear();
        self.finalizer_types.clear();
        self.sync_finalizer_words();
        self.sync_class_plain();
        self.early_drop_types.clear();
        self.finalizable.clear();
    }

    /// A class with a `drop` is an identity: [`Self::cow_unique`] never copies it.
    pub(crate) fn is_identity_type(&self, type_id: u32) -> bool {
        self.has_finalizer(type_id)
    }

    /// Note that `type_id` is a `shared class` (`IDENTITY_TYPE_FLAG`):
    /// copy-on-write leaves its objects as they are ([`Self::never_copied`]).
    pub fn register_identity_type(&mut self, type_id: u32) {
        let word = type_id as usize / 64;
        if self.identity_types.len() <= word {
            self.identity_types.resize(word + 1, 0);
        }
        self.identity_types[word] |= 1 << (type_id % 64);
        if let Some(plan) = self.class_wide.get_mut(common::type_kinds_index(type_id)) {
            *plan = 0;
        }
    }

    /// Whether copy-on-write leaves objects of `type_id` as they are: a
    /// class with a `drop`, or a `shared class`, whose every name holds
    /// the one object.
    fn never_copied(&self, type_id: u32) -> bool {
        type_id == 0
            || self.is_identity_type(type_id)
            || self.identity_types.get(type_id as usize / 64).is_some_and(|w| w & (1 << (type_id % 64)) != 0)
    }

    /// Copy-on-write: a second place now names `v`'s object, so the next
    /// write through either place copies it first. Anything but a class
    /// instance or an array is left alone. A pinned object
    /// ([`Object::is_pinned`]: a name writes it in place, untested) is
    /// never marked: the new place gets a copy of it instead, made as
    /// [`Self::cow_unique`] makes one. So a pinned object is never shared.
    #[inline]
    pub fn cow_share(&mut self, v: Value) -> CowShare {
        match self.find_object_by_addr(v.heap_addr()) {
            Some(obj @ (Object::Instance(_) | Object::Array(_))) if obj.is_pinned() => self.cow_share_pinned(obj),
            Some(obj @ (Object::Instance(_) | Object::Array(_))) => {
                obj.set_shared();
                CowShare::Marked
            }
            _ => CowShare::Untouched,
        }
    }

    /// Whether a write through `obj` must copy it first: a value share
    /// marked it, and, with counts kept, an owner besides the writer's is
    /// still there (reference-count plan step 5: the mark is no longer
    /// sticky once the other names are gone). The mark stays the test of
    /// whether a share happened at all: a name that writes in place by
    /// design (a `mut` capture, a view) counts an owner but shares nothing.
    #[inline]
    fn cow_is_shared(&self, obj: Object) -> bool {
        // One another thread's heap may name is never written in place,
        // whatever its count: a write could hang an object of this heap
        // under it that no marking walk saw (B2.3).
        obj.is_shared() && (!self.rc_counts_live() || obj.rc_count() > 1 || (obj.is_xheap() && !self.cow_reclaim(obj)))
    }

    /// An object of this heap that other threads' heaps named once, now with
    /// its one owner here: no other thread can name it, as every word that
    /// crosses carries an owner (B2.3), so it loses [`FLAG_XHEAP`] and is
    /// written in place again. What it names stays marked. Without this, a
    /// `Vec` an auto-par fork read would be copied on the spawner's next
    /// write, and on every write after each later fork (B2.4). Whether it
    /// was reclaimed.
    #[cold]
    #[inline(never)]
    fn cow_reclaim(&self, obj: Object) -> bool {
        if obj.rc_count() != 1 || !self.owns_slot(obj.addr()) {
            return false;
        }
        // See what the owners that went wrote before their decrements.
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        obj.clear_xheap();
        self.slab.xlive_sub();
        true
    }

    /// A copy's child now has a second owner: marked shared.
    #[inline]
    fn cow_share_child(&self, child: Object) {
        child.set_shared();
    }

    /// [`Self::cow_share`] of a pinned object: a copy of it.
    #[cold]
    #[inline(never)]
    fn cow_share_pinned(&mut self, obj: Object) -> CowShare {
        match self.cow_copy(obj, &mut Vec::new()) {
            Some(copy) => CowShare::Copied(copy),
            // An identity class is never copied: marked as before.
            None => {
                obj.set_shared();
                CowShare::Marked
            }
        }
    }

    /// Copy-on-write: before a write through `v`, a shallow copy of its
    /// object when another place may name it. The original and the copy
    /// then both name the children, so those are marked shared in turn,
    /// and a pinned child is copied for the copy instead.
    /// `None` when `v` can be written in place: not shared, an identity
    /// class, or not a class instance or array.
    pub fn cow_unique(&mut self, v: Value) -> Option<Value> {
        let obj = self.find_object_by_addr(v.heap_addr())?;
        if !self.cow_is_shared(obj) {
            return None;
        }
        let copy = match obj {
            Object::Instance(gc) => {
                let inst = gc.as_ref();
                if self.never_copied(inst.type_id) {
                    return None;
                }
                let slots = inst.storage.as_slice().to_vec();
                let own = inst.own_kinds();
                self.alloc(
                    ObjInstance::with_slots(inst.type_id, slots).with_own_kinds(own),
                    Object::Instance,
                )
                .0
            }
            Object::Array(gc) => {
                let copy = gc.as_ref().copy();
                self.alloc(copy, Object::Array).0
            }
            _ => return None,
        };
        let mut pinned = false;
        copy.for_each_reference(self, &mut |addr, _| {
            if let Some(child @ (Object::Instance(_) | Object::Array(_))) = self.find_object_by_addr(addr) {
                if child.is_pinned() {
                    pinned = true;
                } else {
                    self.cow_share_child(child);
                }
            }
        });
        if pinned {
            self.cow_copy_pinned_children(obj, copy, &mut Vec::new());
        }
        self.cow_copies += 1;
        Some(Value::from(copy.addr()))
    }

    /// A shallow copy of `obj` (a class instance or an array), whose
    /// children both now name: each is marked shared, or, pinned, copied
    /// in turn for the copy (deep through pinned objects; `done` pairs what
    /// this copy made already with its copy, so a child held twice is
    /// copied once: written only below a pinned child, so a plain copy
    /// allocates nothing more than it did).
    /// `None` for an identity class or another kind of object. Allocates
    /// and never collects, as the `Cow` helpers do.
    fn cow_copy(&mut self, obj: Object, done: &mut Vec<(u64, u64)>) -> Option<Value> {
        let copy = match obj {
            Object::Instance(gc) => {
                let inst = gc.as_ref();
                if self.never_copied(inst.type_id) {
                    return None;
                }
                let slots = inst.storage.as_slice().to_vec();
                let own = inst.own_kinds();
                self.alloc(
                    ObjInstance::with_slots(inst.type_id, slots).with_own_kinds(own),
                    Object::Instance,
                )
                .0
            }
            Object::Array(gc) => {
                let copy = gc.as_ref().copy();
                self.alloc(copy, Object::Array).0
            }
            _ => return None,
        };
        let mut pinned = false;
        copy.for_each_reference(self, &mut |addr, _| {
            if let Some(child @ (Object::Instance(_) | Object::Array(_))) = self.find_object_by_addr(addr) {
                if child.is_pinned() {
                    pinned = true;
                } else {
                    self.cow_share_child(child);
                }
            }
        });
        if pinned {
            self.cow_copy_pinned_children(obj, copy, done);
        }
        self.cow_copies += 1;
        Some(Value::from(copy.addr()))
    }

    /// [`Self::cow_copy`] below a pinned child: each pinned child of `copy`
    /// (a fresh copy of `obj`) is copied for it in turn.
    #[cold]
    #[inline(never)]
    fn cow_copy_pinned_children(&mut self, obj: Object, copy: Object, done: &mut Vec<(u64, u64)>) {
        let mut pinned = Vec::new();
        copy.for_each_reference(self, &mut |addr, _| {
            if let Some(child @ (Object::Instance(_) | Object::Array(_))) = self.find_object_by_addr(addr)
                && child.is_pinned()
            {
                pinned.push(child);
            }
        });
        done.push((obj.addr(), copy.addr()));
        for child in pinned {
            let to = match done.iter().find(|&&(from, _)| from == child.addr()) {
                Some(&(_, to)) => Some(Value::from(to)),
                None => {
                    let to = self.cow_copy(child, done);
                    if let Some(to) = to {
                        done.push((child.addr(), to.heap_addr()));
                    }
                    to
                }
            };
            if let Some(to) = to {
                let before = self.rc_before(Value::from(copy.addr()));
                copy.replace_reference(child.addr(), to);
                self.rc_after(before);
            }
        }
    }

    /// How many objects [`Self::cow_unique`] copied.
    pub fn cow_copies(&self) -> u64 {
        self.cow_copies
    }

    /// `--cow-report`: count the copies each site makes from now on.
    pub fn report_cow(&mut self) {
        self.cow_sites = Some(std::collections::HashMap::new());
    }

    pub fn cow_report_on(&self) -> bool {
        self.cow_sites.is_some()
    }

    /// A `Cow` at `site` ran; `mark` is [`Self::cow_copies`] before it.
    pub fn cow_report_note(&mut self, mark: u64, site: u32) {
        if self.cow_copies > mark
            && let Some(sites) = self.cow_sites.as_mut()
        {
            *sites.entry(site).or_insert(0) += 1;
        }
    }

    /// A `Cow` shared an object.
    pub fn note_cow_share(&mut self) {
        self.cow_shares += 1;
    }

    pub fn cow_shares(&self) -> u64 {
        self.cow_shares
    }

    /// The copies by site since [`Self::report_cow`].
    pub fn take_cow_sites(&mut self) -> Option<std::collections::HashMap<u32, u64>> {
        self.cow_sites.take()
    }

    // Compare addresses only. A stale side-list item must not be
    // dereferenced or silently discarded by the WASI parked census.
    pub(crate) fn sole_close_registration(&self, handle: u64) -> bool {
        self.finalizable.as_slice() == [handle]
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn active_close_registrations(&self, chain: &[(u64, u64)]) -> bool {
        self.finalizable.len() == chain.len()
            && chain.iter().all(|(addr, _)| self.finalizable.contains(addr))
    }

    /// A generator suspended with a `defer` armed: it owes a close, which
    /// the collector (or teardown) runs once nothing reaches it.
    pub fn note_closeable(&mut self, object: Object) {
        self.finalizable.push(object.addr());
    }

    /// An enum typed after its allocation (`TagEnumType`).
    pub fn note_enum_type(&mut self, object: Object, type_id: u32) {
        if self.has_finalizer(type_id) {
            self.finalizable.push(object.addr());
            // A resource after all: born immortal under a strategy that
            // counts only resources ([`Self::born_uncounted`]), counted from
            // here, before anything owns it.
            if self.counting.resources_only && object.rc_count() == COUNT_IMMORTAL {
                object.rc_set_count(0);
            }
        }
    }

    /// Write a fresh object into a slab slot and stamp its kind.
    #[inline(always)]
    fn init_slot<T: GcSized, F>(slot: NonNull<GcData<T>>, data: T, map: F, header: u64) -> (Object, Gc<T>)
    where
        F: Fn(Gc<T>) -> Object,
    {
        // Write the header and the payload straight into the slot. Building a
        // `GcData` on the stack first cost a second payload copy, and its
        // misaligned read-back straddled the separately stored header bytes
        // (a store-forwarding stall on every allocation).
        unsafe {
            let p = slot.as_ptr();
            // One word store ([`header_word`]).
            ptr::addr_of_mut!((*p).header).cast::<u64>().write(header);
            ptr::addr_of_mut!((*p).data).write(data);
        }
        let content = Gc::from_slot(slot);
        let object = map(content);
        content.set_kind(object.kind());
        (object, content)
    }

    /// Interns a string and returns its handle. The same reference is returned
    /// for two equal strings.
    pub fn intern(&mut self, data: String) -> RefString {
        #[cfg(feature = "string-audit")]
        eprintln!("intern-policy request owned");
        self.intern_candidate(InternCandidate::Owned(data))
    }

    /// Allocate without interning. Content equality lets concat, format and
    /// decoding skip the intern hash.
    pub fn alloc_string(&mut self, data: String) -> RefString {
        self.alloc(ObjString::new(data), Object::String).1
    }

    /// Allocate bytes `[from, to)` of `src`, sharing its buffer when that is
    /// cheap ([`super::StrData::slice`]). `None` when an offset is out of
    /// range or splits a UTF-8 sequence.
    pub fn alloc_slice(&mut self, src: RefString, from: usize, to: usize) -> Option<RefString> {
        let data = src.as_ref().data.slice(from, to)?;
        Some(self.alloc(ObjString::from_data(data), Object::String).1)
    }

    /// Intern a borrowed string without allocating when it is already cached.
    pub fn intern_str(&mut self, data: &str) -> RefString {
        #[cfg(feature = "string-audit")]
        eprintln!("intern-policy request borrowed");
        self.intern_candidate(InternCandidate::Borrowed(data))
    }

    /// Resolve a literal cache miss. The second result tells the caller
    /// whether to update allocation accounting on this heap.
    pub(crate) fn intern_program_string(&mut self, data: &str) -> (Object, bool) {
        const CACHE: &[u8; 8] = include_bytes!(concat!(env!("OUT_DIR"), "/string_cache.bin"));
        let mode = self.rc_counting() as usize
            | ((crate::memory::capabilities(self.memory()).traces as usize) << 1)
            | ((self.shares_objects() as usize) << 2);
        let target = CACHE[mode];
        #[cfg(feature = "string-audit")]
        eprintln!("cache-policy plan {mode} {target}");
        match target {
            0 | 1 => {
                let obj = Object::String(self.intern_str(data));
                if target == 1 {
                    obj.rc_set_immortal();
                }
                #[cfg(feature = "string-audit")]
                eprintln!("intern-policy pin {mode} {target}");
                (obj, true)
            }
            2 => (crate::frozen::program_string(data), false),
            _ => unreachable!(),
        }
    }

    /// Register an existing string object in the intern table when needed.
    pub fn intern_ref(&mut self, string: RefString) -> RefString {
        #[cfg(feature = "string-audit")]
        eprintln!("intern-policy request managed");
        self.intern_candidate(InternCandidate::Managed(string))
    }

    #[inline]
    fn intern_candidate(&mut self, candidate: InternCandidate<'_>) -> RefString {
        const PLANS: &[u8; 16] = include_bytes!(concat!(env!("OUT_DIR"), "/string_intern.bin"));
        let (text, hash, flags) = match &candidate {
            InternCandidate::Owned(s) => (s.as_str(), ObjString::hash(s), 0),
            InternCandidate::Borrowed(s) => (*s, ObjString::hash(s), 0),
            InternCandidate::Managed(s) => {
                let data = s.as_ref();
                let young = s.header.generation.get() & GEN_YOUNG != 0;
                let foreign = s.header.flag(FLAG_XHEAP) || !self.owns_slot(Object::String(*s).addr());
                (&*data.data, data.hash_code(), 2 | ((young as usize) << 2) | ((foreign as usize) << 3))
            }
        };
        let existing = self.strings.find(text, hash);
        let facts = flags | existing.is_some() as usize;
        #[cfg(feature = "string-audit")]
        eprintln!("intern-policy plan {facts} {}", PLANS[facts]);
        match PLANS[facts] {
            1 => {
                #[cfg(feature = "string-audit")]
                eprintln!("intern-policy reuse");
                existing.expect("checked intern hit")
            }
            2 => {
                let owned = match candidate {
                    InternCandidate::Owned(s) => s,
                    _ => text.to_owned(),
                };
                self.intern_new(owned, hash)
            }
            3 => {
                let InternCandidate::Managed(s) = candidate else { unreachable!() };
                s.as_ref().mark_interned();
                self.strings.insert(s, ());
                #[cfg(feature = "string-audit")]
                eprintln!("intern-policy attach");
                s
            }
            _ => unreachable!(),
        }
    }

    fn intern_new(&mut self, data: String, hash: u32) -> RefString {
        let obj_string = ObjString::with_hash(data, hash);
        let (_, s) = self.alloc_unlocked_in(obj_string, Object::String, false);
        s.as_ref().mark_interned();
        self.strings.insert(s, ());
        #[cfg(feature = "string-audit")]
        eprintln!("intern-policy create");
        s
    }

    /// Allocate a loaded FFI library as `Object::Library`.
    pub fn alloc_library(
        &mut self,
        library: std::sync::Arc<crate::ffi::Library>,
    ) -> (Object, crate::memory::Gc<ObjLibrary>) {
        let obj_lib = ObjLibrary {
            library,
            signatures: Vec::new(),
            by_name: std::collections::HashMap::new(),
            closures: Vec::new(),
            static_symbols: None,
        };
        self.alloc(obj_lib, Object::Library)
    }

    /// Allocate an enum value, reusing the immortal object for unit variants.
    pub fn alloc_enum_value(&mut self, tag: u32, payload: impl Into<EnumPayload>) -> common::Value {
        let payload = payload.into();
        let object = if payload.is_empty() {
            self.immortal_unit_enum(tag)
        } else {
            self.alloc(ObjEnum::new(tag, payload), Object::Enum).0
        };
        common::Value::from(object.addr())
    }

    /// Free the object `v` points at before a collection would, because
    /// the compiler proved nothing else reaches it (`feature/escape-memory`
    /// step 2). `deep` also frees every object it reaches through precise
    /// pointer words. `keep` names objects the runtime still holds itself (frame
    /// pins); those and anything this cannot free safely stay for the GC:
    /// interned strings, the shared unit variants and `()`, objects whose
    /// `drop` has not run (the runtime runs it first when [`Self::early_drops`]
    /// lists it), handles, and everything while a cycle is open. `check` frees nothing and checks the free instead
    /// ([`Self::check_early_free`]). Returns how many objects it freed.
    /// [`Self::early_freed`] lists the addresses it freed.
    pub fn free_early(&mut self, v: Value, deep: bool, check: bool, keep: &dyn Fn(u64) -> bool) -> usize {
        self.early_freed.clear();
        if !deep {
            // One object: no walk.
            let Some(root) = self.early_root(v, keep) else {
                return 0;
            };
            if self.pending_drop(root) {
                return 0;
            }
            if check {
                self.check_early_free(&[root]);
                return 0;
            }
            self.freed_early = true;
            self.early_freed.push(root.addr());
            unsafe { self.dealloc(root) };
            return 1;
        }
        if !check && self.finalizer_types.is_empty() {
            return self.free_deep_unchecked(v, keep);
        }
        let Some((mut found, reaches_drop, _)) = self.early_walk(v, deep, keep) else {
            return 0;
        };
        // A `drop` that has not run yet keeps its object (and what reaches
        // it: the `drop` may read anything the walk would free) for the
        // collector; [`Self::early_drops`] lets the runtime run it first.
        let n = if reaches_drop {
            0
        } else if check {
            self.check_early_free(&found);
            0
        } else {
            self.freed_early = true;
            self.early_freed.extend(found.iter().map(Object::addr));
            for &obj in &found {
                unsafe { self.dealloc(obj) };
            }
            found.len()
        };
        found.clear();
        self.early_scratch.0 = found;
        if n >= RELEASE_CHECK_FREES {
            self.release_chunks_if_due();
        }
        n
    }

    /// A deep [`Self::free_early`] with no `drop` type registered and no
    /// check (#2881): each object is freed as soon as its precise children
    /// are listed, so the walk needs no mark bits and no second pass. A DAG
    /// child named twice is freed once: its slot is poisoned (kind 0) after
    /// the first, and the second visit finds no object there.
    fn free_deep_unchecked(&mut self, v: Value, keep: &dyn Fn(u64) -> bool) -> usize {
        let Some(root) = self.early_root(v, keep) else {
            return 0;
        };
        self.freed_early = true;
        let (found, work, mut children) = std::mem::take(&mut self.early_scratch);
        let mut stack = work;
        stack.clear();
        stack.push(root);
        let mut n = 0;
        while let Some(obj) = stack.pop() {
            children.clear();
            obj.precise_children(self, &mut children);
            // SAFETY: nothing else reaches `obj` (the compiler's proof);
            // its children were read above.
            unsafe { self.dealloc(obj) };
            n += 1;
            for &addr in &children {
                // SAFETY: a precise word of a live object names a slot.
                let Some(child) = (unsafe { Object::from_header(addr) }) else {
                    continue;
                };
                if self.early_freeable(child) && !keep(addr) {
                    // Poisoned at once, so a second name of it in this walk
                    // finds nothing.
                    child.header().kind.set(0);
                    stack.push(child);
                }
            }
        }
        children.clear();
        self.early_scratch = (found, stack, children);
        if n >= RELEASE_CHECK_FREES {
            self.release_chunks_if_due();
        }
        n
    }

    /// The objects an early free of `v` would give back once their `drop`s
    /// ran, in walk order (the root first, a parent before what it
    /// reaches): `None` when the free would free nothing, or when one of
    /// them has a `drop` that may not run there. Empty when no `drop` is
    /// pending. The runtime runs these `drop`s, then calls [`Self::free_early`].
    pub fn early_drops(&mut self, v: Value, deep: bool, keep: &dyn Fn(u64) -> bool) -> Option<Vec<Object>> {
        if self.finalizer_types.is_empty() {
            return Some(Vec::new());
        }
        let (found, reaches_drop, blocked) = self.early_walk(v, deep, keep)?;
        if !reaches_drop {
            return Some(Vec::new());
        }
        if blocked {
            return None;
        }
        let mut drops = Vec::new();
        for obj in found {
            if self.pending_drop(obj) {
                if !Self::finalizer_type_of(obj).is_some_and(|t| self.early_drop_type(t)) {
                    return None;
                }
                drops.push(obj);
            }
        }
        Some(drops)
    }

    /// The objects an early free of `v` gives back, whether a pending
    /// `drop` object is among them or reached from them, and whether one
    /// it reaches stays behind (shared or kept). `None` when it
    /// frees nothing (a collection is under way, the root is kept or not
    /// freeable). A pending `drop` object is walked like any other.
    fn early_walk(&mut self, v: Value, deep: bool, keep: &dyn Fn(u64) -> bool) -> Option<(Vec<Object>, bool, bool)> {
        let root = self.early_root(v, keep)?;
        let mut reaches_drop = self.pending_drop(root);
        if !deep {
            return Some((vec![root], reaches_drop, false));
        }
        let mut blocked = false;
        let (mut found, mut work, mut children) = std::mem::take(&mut self.early_scratch);
        found.clear();
        found.push(root);
        // Every mark bit is clear while idle: a set bit means visited.
        work.clear();
        root.mark(&mut work);
        children.clear();
        let mut i = 0;
        while i < found.len() {
            // Walk in `found` order (breadth first): a parent comes before
            // what it reaches, so its `drop` runs first.
            let obj = found[i];
            i += 1;
            work.clear();
            obj.precise_children(self, &mut children);
            for addr in children.drain(..) {
                // SAFETY: a precise pointer word of a live object names a
                // live object (`precise_children` keeps slab addresses only).
                let Some(child) = (unsafe { Object::from_header(addr) }) else {
                    continue;
                };
                if child.is_marked() {
                    continue;
                }
                let pending = self.pending_drop(child);
                reaches_drop |= pending;
                if self.early_freeable(child) && !keep(addr) {
                    child.mark(&mut work);
                    found.push(child);
                } else if pending {
                    // A `drop` the free leaves pending reads what it
                    // reaches when it runs.
                    blocked = true;
                }
            }
        }
        for obj in &found {
            obj.unmark();
        }
        work.clear();
        self.early_scratch = (Vec::new(), work, children);
        Some((found, reaches_drop, blocked))
    }

    /// The object an early free of `v` starts at: `None` when it is kept or
    /// not freeable.
    fn early_root(&self, v: Value, keep: &dyn Fn(u64) -> bool) -> Option<Object> {
        let root = self.find_object_by_addr(v.heap_addr())?;
        (self.early_freeable(root) && !keep(root.addr())).then_some(root)
    }

    /// The addresses the last [`Self::free_early`] gave back.
    pub fn early_freed(&self) -> &[u64] {
        &self.early_freed
    }

    /// Whether `addr` may be a slot [`Self::free_early`] gave back: a stale
    /// reference there is no heap corruption.
    pub fn early_freed_slot(&self, addr: u64) -> bool {
        self.freed_early && self.slab.contains_slot(addr)
    }

    /// `--early-free check`: abort when an early free of `found` (its
    /// root first) would free an object something outside it still owns
    /// ([`Self::early_free_violation`]).
    fn check_early_free(&self, found: &[Object]) {
        if let Some(why) = self.early_free_violation(found) {
            eprintln!("early free check: {why}");
            std::process::abort();
        }
    }

    /// The root of `found` may be owned once, by the frame that frees it;
    /// every other object only by the pointer words of the objects freed
    /// with it. A count above that is an owner the free would leave
    /// naming a freed slot.
    pub(crate) fn early_free_violation(&self, found: &[Object]) -> Option<String> {
        let mut inside: HashMap<u64, u32> = HashMap::new();
        let mut children = Vec::new();
        for obj in found {
            children.clear();
            obj.precise_children(self, &mut children);
            for &a in &children {
                *inside.entry(a).or_insert(0) += 1;
            }
        }
        found.iter().enumerate().find_map(|(i, obj)| {
            let count = obj.rc_count();
            let owned = inside.get(&obj.addr()).copied().unwrap_or(0) + u32::from(i == 0);
            (count != COUNT_IMMORTAL && count > owned).then(|| {
                format!(
                    "{} at {:#x} was freed while something else owns it (count {count}, {owned} owners freed with it)",
                    counting::rc::kind_name(*obj),
                    obj.addr()
                )
            })
        })
    }

    /// Whether `obj` is an object of a type with a `drop`.
    fn finalizer_object(&self, obj: Object) -> bool {
        !self.finalizer_types.is_empty() && Self::finalizer_type_of(obj).is_some_and(|t| self.has_finalizer(t))
    }

    /// Match the build-folded Coil key lazily. Ordinary objects need
    /// no extra header load. Both release_action and cycle admission use it.
    #[inline(always)]
    pub(super) fn release_pending(&self, obj: Object) -> bool {
        let [registered, claimed] = *include_bytes!(concat!(env!("OUT_DIR"), "/release_pending.bin"));
        u8::from(self.finalizer_object(obj)) == registered && u8::from(obj.is_finalized()) == claimed
    }

    /// Whether `obj` has a `drop` that has not run yet.
    pub(super) fn pending_drop(&self, obj: Object) -> bool {
        self.finalizer_object(obj)
            && matches!(obj, Object::Instance(_) | Object::Enum(_))
            && !obj.is_finalized()
    }

    /// Whether [`Self::free_early`] may free `obj` (when nothing reaches it).
    fn early_freeable(&self, obj: Object) -> bool {
        match obj {
            Object::String(s) => {
                // Interning hashes a string first; an unhashed one is not interned.
                let s_ref = s.as_ref();
                !s_ref.interned() || self.strings.find(&s_ref.data, s_ref.hash_code()).is_none_or(|i| i.as_ptr() != s.as_ptr())
            }
            Object::Array(_) => true,
            // An object whose `drop` is pending is walked; [`Self::free_early`]
            // leaves it to the collector unless its `drop` already ran.
            Object::Enum(e) => !e.as_ref().payload.is_empty(),
            Object::Instance(_) => true,
            _ => false,
        }
    }

    /// Returns the number of bytes that are being allocated.
    pub const fn size(&self) -> usize {
        self.counts.alloc_bytes
    }

    /// Limit the heap to `cap` bytes (`usize::MAX`: unlimited). The heap
    /// itself never refuses an allocation; the runtime checks
    /// [`Self::over_byte_cap`] at its GC safepoints.
    pub fn set_byte_cap(&mut self, cap: usize) {
        self.host_cap = cap;
        self.byte_cap = cap.min(Self::option_or(self.options.capacity, usize::MAX));
        self.gc_next_threshold = self.gc_next_threshold.min(self.byte_cap);
    }

    fn option_or(value: u64, default: usize) -> usize {
        if value == 0 { default } else { usize::try_from(value).unwrap_or(usize::MAX) }
    }

    /// Apply program defaults without relaxing a host-imposed cap.
    pub fn set_memory_options(&mut self, options: common::MemoryOptions) {
        self.options = options;
        self.gc_next_threshold = Self::option_or(options.gc_threshold, GC_NEXT_THRESHOLD);
        self.set_byte_cap(self.host_cap);
    }

    /// Whether this heap, whose job is done, can be taken over whole by
    /// another heap ([`Self::absorb`], #2927): no other heap names an
    /// object of it, and it keeps no per-object state besides its slots
    /// (weak handles, objects due a `drop` or a finalizer, counts left
    /// pending), and its live objects fill at least
    /// a quarter of its resident chunks: a small result spread over a
    /// chunk per size class would pin each of them in the taker for as
    /// long as it lives (4200 kept thread results map over 1 GiB), so it
    /// is shared or copied instead. Call [`Self::promote_young`] first.
    pub(crate) fn adoptable(&self) -> bool {
        let facts = AdoptionFacts {
            shares: self.shares_objects() as u64,
            frees: crate::memory::capabilities(self.memory).frees as u64,
            xlive: self.xlive(),
            remote: self.slab.remote_frees_due() as u64,
            young: self.slab.has_young_chunks() as u64,
            active_bumps: !self.slab.bumps_clear() as u64,
            weak: self.weaks.len() as u64,
            finalizable: self.finalizable.len() as u64,
            due: self.counting.due.len() as u64,
            pending: self.counting.pending.borrow().len() as u64,
            exempt: self.counting.leak_exempt.len() as u64,
            live_bytes: self.counts.alloc_bytes as u64,
        };
        facts.eligible(self.slab.resident_bytes())
    }

    /// Take over `other`, a done job's heap that [`Self::adoptable`]
    /// accepts: its objects become this heap's own, where they are, and
    /// are counted and freed as any other (#2927). A job's result so
    /// joins its spawner's heap without a walk that marks it shared.
    pub(crate) fn absorb(&mut self, mut other: Heap) {
        debug_assert!(other.adoptable());
        // What the job heaps it took over mapped goes back for new job
        // heaps once it is empty, instead of staying here while they map
        // fresh chunks.
        let mut counts = [
            self.adopted_chunks as u64, other.slab.chunk_count() as u64,
            self.counts.alloc_bytes as u64, other.counts.alloc_bytes as u64,
            self.counts.live_count as u64, other.counts.live_count as u64,
        ];
        // SAFETY: the helper updates only the joiner words of this local
        // six-word array. It cannot inspect either slab or access the stock.
        let budget = unsafe {
            crate::native::bootstrap::adoption_counts(
                std::ptr::null(), counts.as_mut_ptr() as u64, Slab::return_interval() as u64,
            )
        } as usize;
        if budget != 0 {
            self.slab.give_back_empty_chunks(budget);
        }
        let slab = std::mem::replace(&mut other.slab, Slab::new());
        self.slab.absorb(slab);
        debug_assert_eq!(counts[2] as usize, self.counts.alloc_bytes + other.counts.alloc_bytes);
        debug_assert_eq!(counts[4] as usize, self.counts.live_count + other.counts.live_count);
        self.adopted_chunks = counts[0] as usize;
        self.counts.alloc_bytes = counts[2] as usize;
        self.counts.live_count = counts[4] as usize;
        other.counts.alloc_bytes = 0;
        other.counts.live_count = 0;
        self.ffi_strings.append(&mut other.ffi_strings);
    }

    /// An empty heap with this one's settings.
    pub(crate) fn emptied(&self) -> Self {
        let mut heap = Self::default();
        heap.set_nursery(self.nursery);
        heap.set_memory_options(self.options);
        heap.set_byte_cap(self.host_cap);
        heap.memory = self.memory;
        heap.counting.on = self.counting.on;
        heap.counting.frees = self.counting.frees;
        heap.counting.resources_only = self.counting.resources_only;
        heap.counting.born_header = self.counting.born_header;
        if let Some(code) = self.slab.code() {
            heap.set_strategy(code);
        }
        heap.sync_inline_gate();
        heap
    }

    pub(crate) fn slab_code(&self) -> Option<&std::sync::Arc<crate::native::NativeCode>> {
        self.slab.code()
    }

    /// Take young slots from the program's strategy's compiled entries
    /// ([`crate::native::NativeCode::strategy`]) or the embedded Coil slab.
    pub fn set_strategy(&mut self, code: &std::sync::Arc<crate::native::NativeCode>) {
        self.slab.set_code(code);
        #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
        self.sync_inline_gate();
        let table = code.strategy();
        self.strategy = table;
        if (table.alloc.is_some() || table.refill.is_some()) && self.strategy_ctx.is_empty() {
            self.strategy_ctx = vec![0u64; crate::native::STRATEGY_CTX_WORDS].into_boxed_slice();
        }
    }

    /// The strategy context's words for a call on this heap: its counters
    /// and cursors (the cursors move as classes are made).
    fn strategy_ctx_ptr(&mut self) -> *mut u64 {
        let (counts, bumps) = self.inline_alloc_ptrs();
        let ctx = &mut self.strategy_ctx;
        ctx[crate::native::STRATEGY_COUNTS] = counts as u64;
        ctx[crate::native::STRATEGY_BUMPS] = bumps as u64;
        ctx.as_mut_ptr()
    }

    /// A young slot of `layout` from the strategy's `alloc`, which counts
    /// it as one live object; `None` when it has none to give (no strategy
    /// code, a class native code does not bump, its gate shut or its chunk
    /// spent).
    #[inline]
    fn strategy_young_slot(&mut self, layout: Layout) -> Option<NonNull<u8>> {
        let f = self.strategy.alloc?;
        let (slot, _) = super::slab::slot_dims(layout);
        let class = self.slab.young_cursor(super::slab::Slab::class_of(layout))?;
        // The hook reads the counters and cursors only.
        let ctx = self.strategy_ctx_ptr();
        // SAFETY: the backend's entry for this ABI; the context names this
        // heap's counters and cursors, which outlive the call.
        let p = unsafe { f.call(ctx, class as u64, slot as u64) };
        NonNull::new(p as usize as *mut u8)
    }

    /// The cap from [`Self::set_byte_cap`].
    pub fn byte_cap(&self) -> usize {
        self.byte_cap
    }

    /// True when the heap holds more than [`Self::set_byte_cap`] allows.
    #[inline]
    pub fn over_byte_cap(&self) -> bool {
        self.counts.alloc_bytes > self.byte_cap
    }

    /// Slab chunks currently mapped (64KiB each). Sweep does not unmap.
    pub fn slab_chunk_count(&self) -> usize {
        self.slab.chunk_count()
    }

    /// Mapped slab bytes (not payload `Vec`s).
    pub fn mapped_bytes(&self) -> usize {
        self.slab.mapped_bytes()
    }

    /// Number of live heap objects (for GC pressure after `HostInvoke`).
    #[inline]
    pub fn live_object_count(&self) -> usize {
        self.counts.live_count
    }

    /// Whether an allocation's safepoint has work: `drop`s counts left due,
    /// the cycle collector on allocation pressure, or a heap over its cap
    /// ([`crate::collect::safepoint`]).
    #[inline]
    /// Give the pages of empty chunks back to the OS when the slab holds
    /// well over twice what is live ([`RELEASE_SLACK`] past it), and the
    /// heap shrank or grew by that much since the last release, so a steady
    /// program never rescans. Returns bytes released.
    pub fn release_chunks_if_due(&mut self) -> usize {
        let live = self.counts.alloc_bytes;
        let resident = self.slab.resident_bytes();
        let snapshot = [resident as u64, live as u64, self.release_resident as u64, self.release_live as u64];
        let due = self.strategy.release_due
            .unwrap_or(crate::native::SlabFn::Native(crate::native::bootstrap::release_due));
        // SAFETY: the trusted hook only reads the four byte counts.
        if unsafe { due.call(std::ptr::null(), snapshot.as_ptr() as u64, RELEASE_SLACK as u64) } == 0 {
            return 0;
        }
        let bytes = self.slab.release_empty_chunks();
        self.release_live = live;
        self.release_resident = self.slab.resident_bytes();
        bytes
    }

    /// Other threads left objects of this heap to free
    /// ([`Self::drain_remote_frees`]).
    #[inline]
    pub fn slab_remote_frees_due(&self) -> bool {
        self.slab.remote_frees_due()
    }

    /// A `drop` (or a generator's close) waits for the next safepoint.
    #[inline]
    pub fn drops_due(&self) -> bool {
        !self.counting.due.is_empty()
    }

    pub fn safepoint_due(&self) -> bool {
        !self.counting.due.is_empty() || self.cycles_due() || self.over_byte_cap() || self.slab.remote_frees_due() || super::orphans_due()
    }

    /// The heap grew past its threshold since the last collection, under a
    /// strategy that collects ([`common::MemoryStrategy::collects`]): run
    /// its collector.
    #[inline]
    pub fn cycles_due(&self) -> bool {
        // The strategy last: past the threshold is rare, so the check a
        // safepoint makes stays one compare.
        (self.rc_check_due() || (self.auto_cycles && self.counts.alloc_bytes > self.gc_next_threshold)) && crate::memory::capabilities(self.memory).collects
    }

    /// The `rc-check` build collects at every safepoint, and the tracing
    /// collector once its heap has grown by [`RC_CHECK_TRACE_BYTES`] since
    /// its last trace: each trace reads the running thread's stacks, which in
    /// a program of many threads costs a hundred times what the cycle
    /// collector's pass does.
    #[inline(always)]
    fn rc_check_due(&self) -> bool {
        #[cfg(feature = "rc-check")]
        {
            if !crate::memory::capabilities(self.memory).traces {
                return true;
            }
            let next = if self.counting.cycle_runs == 0 { RC_CHECK_TRACE_BYTES } else { self.gc_next_threshold };
            self.counts.alloc_bytes > next
        }
        #[cfg(not(feature = "rc-check"))]
        false
    }

    /// Whether allocation pressure runs the cycle collector
    /// ([`Self::set_auto_cycles`]).
    pub fn auto_cycles(&self) -> bool {
        self.auto_cycles
    }

    /// Whether allocation pressure runs the cycle collector; off, only an
    /// explicit collection does. Counts still free what has no cycle.
    pub fn set_auto_cycles(&mut self, on: bool) {
        self.auto_cycles = on;
    }

    /// Cycle collections run on this heap.
    pub fn cycle_runs(&self) -> u64 {
        self.counting.cycle_runs
    }

    /// Whether a `#[realtime]` call is running on this heap's thread.
    #[inline]
    pub fn watching(&self) -> bool {
        self.watch
    }

    /// Start or stop watching for a `#[realtime]` call: closed, native code
    /// allocates and frees through the runtime, which counts.
    pub fn set_watch(&mut self, on: bool) {
        if self.watch != on {
            self.watch = on;
            self.sync_inline_gate();
        }
    }

    /// What [`crate::realtime`] compares across a call: objects allocated
    /// through the runtime, live objects, array grows, cycle collections.
    pub fn watch_counts(&self) -> (u64, usize, u64, u64) {
        (self.runtime_allocs, self.counts.live_count, self.array_grows, self.counting.cycle_runs)
    }

    /// Allocate instances, enums, boxes, tuples, arrays and closures in the
    /// nursery (the runtime turns it on; `--nursery off` keeps it off).
    pub fn set_nursery(&mut self, on: bool) {
        self.nursery = on;
        self.sync_inline_gate();
    }

    pub fn nursery(&self) -> bool {
        self.nursery
    }

    /// Lower the byte threshold so the next [`Self::cycles_due`]
    /// check fires (test helper).
    #[cfg(test)]
    pub fn set_gc_threshold_for_test(&mut self, bytes: usize) {
        self.gc_next_threshold = bytes;
    }

    /// Set what the threshold after a collection depends on (test helper).
    #[cfg(test)]
    pub(crate) fn set_threshold_inputs_for_test(&mut self, alloc_bytes: usize, options: common::MemoryOptions, byte_cap: usize) {
        self.counts.alloc_bytes = alloc_bytes;
        self.options = options;
        self.byte_cap = byte_cap;
    }

    /// The threshold the next [`Self::cycles_due`] check compares against
    /// (test helper).
    #[cfg(test)]
    pub(crate) fn gc_threshold_for_test(&self) -> usize {
        self.gc_next_threshold
    }

    /// What `cycles_ran` computed in Rust before `mem::slab::next_threshold`
    /// took it over: the oracle the parity tests hold the Coil hook to.
    #[cfg(test)]
    pub(crate) fn rust_threshold_for_test(alloc_bytes: usize, options: common::MemoryOptions, byte_cap: usize) -> usize {
        let growth = Self::option_or(options.growth_factor, GC_GROWTH_FACTOR).max(2);
        let floor = Self::option_or(options.gc_threshold, GC_NEXT_THRESHOLD);
        alloc_bytes.saturating_mul(growth).max(floor).min(byte_cap)
    }

    /// Count an array's storage change (see [`ObjArray::take_resize`]).
    #[inline]
    pub fn account_array(&mut self, arr: &mut ObjArray) {
        if let Some((old, new)) = arr.take_resize() {
            self.account_resize(old, new);
        }
    }

    /// Adjust tracked heap bytes after an in-place grow/shrink of a managed
    /// object's internal Rust allocation (for example `ObjArray.elements`).
    pub fn account_resize(&mut self, old_size: usize, new_size: usize) {
        if new_size > old_size {
            self.array_grows += 1;
        }
        if new_size >= old_size {
            self.counts.alloc_bytes += new_size - old_size;
        } else {
            self.counts.alloc_bytes -= old_size - new_size;
        }
    }

    /// Offer `slot`, a young enum slot [`Self::rc_take_slot`] emptied, to
    /// the next allocation ([`Self::alloc_unlocked_in`]).
    pub(crate) fn offer_enum_slot(&mut self, slot: u64) {
        // An enum's and an instance's slots are one layout, so either takes
        // the other's.
        const { assert!(size_of::<GcData<ObjEnum>>() == size_of::<GcData<ObjInstance>>() && align_of::<GcData<ObjEnum>>() == align_of::<GcData<ObjInstance>>()) };
        self.drop_offered_slot();
        self.reuse = (slot, Layout::new::<GcData<ObjEnum>>(), true);
    }

    /// Free an offered slot no allocation took: the placeholder
    /// [`Self::hold_slot`] left there, named by nothing else.
    pub(crate) fn drop_offered_slot(&mut self) {
        let (addr, ..) = std::mem::replace(&mut self.reuse, (0, Layout::new::<u8>(), false));
        if addr == 0 {
            return;
        }
        // SAFETY: a held slot's placeholder, which only the offer names.
        unsafe { self.dealloc(Object::Instance(Gc::from_addr(addr))) };
    }

    /// Bytes a held slot's placeholder counts ([`Self::hold_slot`]), as
    /// [`Object::size`] counts an instance with no spilled fields.
    pub const HELD_SLOT_BYTES: usize = PACED_HEADER_BYTES + std::mem::size_of::<ObjInstance>();

    /// Empty `object`, an enum or instance whose count reached zero and
    /// whose words were released, into a placeholder for the `AllocAt` that
    /// will fill its slot: an instance of no class with no fields, count
    /// one (the frame's), counted live. A frame that unwinds before the
    /// allocation releases it as any object it owned.
    ///
    /// # Safety
    /// Nothing that will be read again names `object` as what it was.
    #[inline]
    pub(super) unsafe fn hold_slot(&mut self, object: Object) {
        const { assert!(size_of::<ObjEnum>() == size_of::<ObjInstance>()) };
        let spilled = match object {
            Object::Enum(e) => e.as_ref().payload.spill_capacity() != 0,
            Object::Instance(i) => {
                debug_assert!(!i.as_ref().slots_trail(), "a wide slot is never held");
                i.as_ref().storage.spill_capacity() != 0
            }
            _ => unreachable!("only an enum's or an instance's slot is held"),
        };
        let addr = object.addr();
        // Inline words own nothing to drop, and count what the
        // placeholder does.
        if spilled {
            let size = object.size();
            unsafe { object.recycle_payload() };
            self.counts.alloc_bytes = self.counts.alloc_bytes - size + Self::HELD_SLOT_BYTES;
        }
        let p = addr as *mut GcData<ObjInstance>;
        // SAFETY: the slot is this layout ([`Self::offer_enum_slot`]). An
        // inline payload sits where an instance's fields do (both
        // `repr(C)`, [`ObjInstance`]), so it is emptied in place; a spilled
        // one was dropped.
        unsafe {
            if spilled {
                ptr::addr_of_mut!((*p).data).write(ObjInstance::default());
            } else {
                (*p).data.type_id = 0;
                (*p).data.storage.clear_inline();
            }
            (*p).header.kind.set(KIND_INSTANCE);
            (*p).header.generation.set(GEN_YOUNG);
            (*p).header.count.store(1, Ordering::Relaxed);
        }
    }

    /// Deallocates an object.
    ///
    /// ## Safety
    ///
    /// + The caller must ensure that no other piece of code will ever use this
    ///   reference. Otherwise, we'll risk dereferencing a dangling pointer.
    /// + Before calling this method, the caller must ensure that the object was
    ///   removed from the linked list of heap-allocated objects.
    unsafe fn dealloc(&mut self, object: Object) {
        // SAFETY: the caller's.
        each_kind!(object, r => unsafe { self.dealloc_gc(r) })
    }

    /// [`Self::dealloc`] of an object of a known kind: one dispatch, the
    /// size, the slot's class and the payload's drop all static.
    ///
    /// ## Safety
    ///
    /// As [`Self::dealloc`].
    #[inline(always)]
    pub(super) unsafe fn dealloc_gc<T: GcSized>(&mut self, gc: Gc<T>) {
        // As [`Object::size`] counts it: the paced header and the payload.
        let size = gc.size();
        self.counts.alloc_bytes -= size;
        debug_assert!(self.counts.live_count > 0);
        self.counts.live_count -= 1;
        let p = gc.as_ptr();
        // SAFETY: the slot holds a live object until `recycle` below.
        if unsafe { (*p).header.flag(FLAG_XHEAP) } {
            self.slab.xlive_sub();
        }
        // SAFETY: as above.
        let young = unsafe { (*p).header.generation.get() } & GEN_YOUNG != 0;
        let ptr = unsafe { NonNull::new_unchecked(p as *mut u8) };
        // The slot's class is its kind's layout's (every allocation path
        // takes a slot of that class), so no chunk lookup finds it.
        let key = Slab::class_of(gc.as_ref().slot_layout());
        unsafe { gc.recycle() };
        if young {
            self.slab.free_young_in_class(key, ptr);
        } else {
            self.slab.free_in_class(key, ptr);
        }
    }

    /// Clear the [`Object::Weak`] handles that name `addr`, an object whose
    /// last strong reference just went (reference-count plan step 7).
    pub fn clear_weaks_to(&self, addr: u64) {
        for &w in &self.weaks {
            if let Some(Object::Weak(gc)) = self.find_object_by_addr(w) {
                let weak = gc.as_ref();
                if !weak.cleared.get() && weak.target.get().heap_addr() == addr {
                    weak.cleared.set(true);
                    weak.target.set(Value::from(0i64));
                }
            }
        }
    }

    /// The shared function value at `entry` that captures and fills
    /// nothing. Such a value holds only its entry and arity, so every
    /// evaluation of a lambda without captures (one per loop pass) can be
    /// one object instead of a nursery allocation per pass (#2251).
    pub fn immortal_plain_fn(&mut self, entry: u32, arity: u32, is_rest: bool) -> Option<Object> {
        // One word per value (a lambda's evaluation looks it up each time):
        // the entry, then the arity and the rest flag above it.
        let key = u64::from(entry) | (u64::from(arity) << 32) | (u64::from(is_rest) << 63);
        if let Some(obj) = self.immortal_fns.get(&key) {
            return Some(*obj);
        }
        let pfn = ObjFn { entry, arity, is_rest, filled_mask: 0, captured_args: Vec::new(), captures: Vec::new(), dicts: None, word_kinds: 0 };
        // Old: a root for the runtime's lifetime, never worth a nursery copy.
        let (object, _) = self.alloc_unlocked_in(pfn, Object::Fn, false);
        object.rc_set_immortal();
        self.immortal_fns.insert(key, object);
        Some(object)
    }

    /// The shared empty tuple `()`. It has no elements to change, so every
    /// `()` (a `Result<(), E>` `Ok`, a unit return) can be one object.
    pub fn immortal_empty_tuple(&mut self) -> Object {
        self.immortal_unit_enum(common::PRODUCT_TAG)
    }

    /// Return a shared arity-0 enum for `tag`, allocating once per tag.
    pub fn immortal_unit_enum(&mut self, tag: u32) -> Object {
        let fast = self.unit_enums.get(tag as usize);
        if let Some(slot) = fast
            && let addr = slot.load(Ordering::Acquire)
            && addr != 0
            // SAFETY: the slot names the immortal enum it was given.
            && let Some(obj) = unsafe { Object::from_header(addr) }
        {
            return obj;
        }
        let obj = match self.immortal_enums.get(&tag) {
            Some(obj) => *obj,
            None if self.immortals_in_arena => {
                let object = crate::frozen::unit_enum(tag);
                self.immortal_enums.insert(tag, object);
                object
            }
            None => {
                let obj_enum = crate::memory::ObjEnum::new(tag, EnumPayload::empty());
                let (object, _) = self.alloc_unlocked(obj_enum, Object::Enum);
                object.rc_set_immortal();
                self.immortal_enums.insert(tag, object);
                object
            }
        };
        if let Some(slot) = self.unit_enums.get(tag as usize) {
            slot.store(obj.addr(), Ordering::Release);
        }
        obj
    }

    /// Install the program's per-class field word kinds.
    pub fn set_class_word_kinds(&mut self, table: std::sync::Arc<Vec<Box<[u8]>>>) {
        self.class_layout = table
            .iter()
            .enumerate()
            .map(|(index, row)| ClassLayout::new(index, row))
            .collect();
        self.class_kinds = table;
        self.sync_class_plain();
    }

    /// Rebuild [`Self::class_plain`] from the class rows and the finalizer
    /// types.
    fn sync_class_plain(&mut self) {
        const _: () = assert!(INSTANCE_WIDE_FIELDS <= 8 && INSTANCE_INLINE_FIELDS == ENUM_INLINE_ARITY);
        let (plain, wide): (Vec<u32>, Vec<u32>) = self
            .class_kinds
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let type_id = if index % 2 == 1 { common::RECORD_TYPE_ID_BASE + (index / 2) as u32 } else { (index / 2) as u32 };
                if row.is_empty() || type_id == 0 || row.len() > INSTANCE_WIDE_FIELDS || self.has_finalizer(type_id) {
                    return (0, 0);
                }
                let mut packed = 0u32;
                for (i, &k) in row.iter().enumerate() {
                    if !matches!(k, common::WORD_SCALAR | common::WORD_BYTE | common::WORD_POINTER) {
                        return (0, 0);
                    }
                    packed |= u32::from(k) << (2 * i);
                }
                if row.len() <= INSTANCE_INLINE_FIELDS {
                    (packed, 0)
                } else if self.never_copied(type_id) {
                    (0, 0)
                } else {
                    (0, packed | ((row.len() as u32) << 16))
                }
            })
            .unzip();
        self.class_wide = wide;
        self.class_wide_at = self.class_wide.as_ptr() as u64;
        self.class_plain = plain;
        self.class_plain_at = self.class_plain.as_ptr() as u64;
        self.class_plain_len = self.class_plain.len() as u64;
        // Both the registered type set and the class table refresh here.
        #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
        self.sync_inline_gate();
    }

    /// True when an instance of `type_id` with `n` slots holds numbers only.
    #[inline]
    pub fn class_leaf(&self, type_id: u32, n: usize) -> bool {
        self.class_layout.get(common::type_kinds_index(type_id)).is_some_and(|layout| n <= layout.scalar_prefix())
    }

    /// True when `type_id`'s row has a tagged slot ([`common::WORD_TAGGED`]).
    #[inline]
    pub fn class_has_tagged(&self, type_id: u32) -> bool {
        self.class_field_kinds(type_id).contains(&common::WORD_TAGGED)
    }

    /// Word kinds of `type_id`'s typed fields (empty = all unknown).
    #[inline]
    pub fn class_field_kinds(&self, type_id: u32) -> &[u8] {
        self.class_kinds
            .get(common::type_kinds_index(type_id))
            .map_or(&[][..], |row| &row[..])
    }

    /// Every live object, in slab order.
    pub fn objects(&self) -> HeapIter<'_> {
        HeapIter {
            slab: &self.slab,
            cur: super::slab::SlotCursor::default(),
        }
    }

    /// Find a heap object by its address (mapped slot + header kind).
    #[inline]
    pub fn find_object_by_addr(&self, addr: u64) -> Option<Object> {
        if addr == 0 {
            return None;
        }
        if !self.slab.contains_slot(addr) && super::published_owner(addr).is_none() {
            return None;
        }
        // SAFETY: a slot of this heap, or of a published one (another
        // thread's, or the frozen arena behind `thread::Shared`), which
        // outlives this read.
        unsafe { Object::from_header(addr) }
    }

    /// Put this heap's chunks in the process-wide directory, so every
    /// thread's lookups find its objects; returns its heap id (1..=254).
    /// The heap must then outlive every thread that may hold a word into it.
    pub fn publish(&mut self) -> super::HeapId {
        self.slab.publish()
    }

    /// [`Self::publish`] for a program whose threads share objects (B2.3):
    /// later unit variants come from the frozen arena, which every thread
    /// reads and nothing frees. Returns the heap id.
    pub fn publish_for_threads(&mut self) -> super::HeapId {
        if !self.immortals_in_arena {
            self.immortals_in_arena = true;
            // The variants made before stay this heap's: a value naming one
            // is copied, not shared.
            self.immortal_enums.clear();
            for slot in &self.unit_enums {
                slot.store(0, Ordering::Release);
            }
        }
        self.publish()
    }

    /// This is the program's main heap, which lives until the threads it
    /// started are joined.
    pub fn set_lives_for_program(&mut self) {
        self.lives_for_program = true;
    }

    /// Whether `o` is a constant other threads may name in place, as they
    /// do the frozen arena's objects: an immortal string or unit variant of
    /// the program's main heap, made before its first thread (later ones
    /// come from the arena). Its count never changes and nothing frees it
    /// while a thread runs.
    pub(crate) fn constant_for_threads(&self, o: Object) -> bool {
        self.lives_for_program
            && o.rc_count() == COUNT_IMMORTAL
            && match o {
                Object::String(_) => true,
                Object::Enum(e) => e.as_ref().payload.is_empty(),
                _ => false,
            }
            && self.owns_slot(o.addr())
    }

    /// Whether this heap shares objects with other threads' heaps
    /// ([`Self::publish_for_threads`]).
    #[inline]
    pub fn shares_objects(&self) -> bool {
        self.immortals_in_arena
    }

    /// Whether `addr` is an object slot of this heap's own.
    #[inline]
    pub fn owns_slot(&self, addr: u64) -> bool {
        self.slab.contains_slot(addr)
    }

    /// `n` more of this heap's objects may be named by other heaps.
    pub(crate) fn xlive_add(&self, n: u64) {
        self.slab.xlive_add(n);
    }

    /// How many of this heap's objects other heaps may name are alive.
    pub fn xlive(&self) -> u64 {
        self.slab.xlive()
    }

    /// Mark this heap an orphan or not ([`super::adopt_orphan`]).
    pub(super) fn set_orphaned(&self, on: bool) {
        self.slab.set_orphaned(on);
    }

    /// This heap's id, 0 while unpublished ([`Self::publish`]).
    pub fn heap_id(&self) -> super::HeapId {
        self.slab.heap_id()
    }

    /// The span check of the typed reads (`fn_at`, `str_at`, `array_at`):
    /// this heap's chunks or a published heap's.
    #[inline]
    pub(super) fn typed_may_contain(&self, addr: u64) -> bool {
        self.slab.may_contain(addr) || super::published_may_contain(addr)
    }

    /// The function object at `addr`, for a word whose static type is a
    /// function (a code offset or an `ObjFn`): a range check and the
    /// header kind, without [`Self::find_object_by_addr`]'s slot search,
    /// which a typed word does not need. `None` for anything else.
    #[inline]
    pub fn fn_at(&self, addr: u64) -> Option<Gc<ObjFn>> {
        if addr == 0 || !addr.is_multiple_of(crate::memory::OBJECT_ALIGN) || !self.typed_may_contain(addr) {
            return None;
        }
        // SAFETY: the slab's range stays mapped and a function value's
        // word is a slot start; a header kind is read either way.
        let header = unsafe { &*(addr as *const GcHeader) };
        // Kind 12 is `Object::Fn` (see `Object::from_header`).
        (header.kind.get() == 12).then(|| unsafe { Gc::from_addr(addr) })
    }

    /// Whether the function value `f` lives as long as the program
    /// ([`Self::immortal_plain_fn`]): its address is never reused.
    pub fn fn_is_immortal(f: Gc<ObjFn>) -> bool {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        let header = unsafe { &*(f.as_ptr() as *const GcHeader) };
        header.count.load(Ordering::Relaxed) == COUNT_IMMORTAL
    }

    /// The string object at `addr`, for a word whose static type is
    /// `string`: a range check and the header kind, as [`Self::fn_at`]
    /// reads a function. `None` for anything else.
    #[inline]
    pub fn str_at(&self, addr: u64) -> Option<RefString> {
        if addr == 0 || !addr.is_multiple_of(crate::memory::OBJECT_ALIGN) || !self.typed_may_contain(addr) {
            return None;
        }
        // SAFETY: as in `fn_at`: a string value's word is a slot start in
        // the slab's mapped range.
        let header = unsafe { &*(addr as *const GcHeader) };
        // Kind 1 is `Object::String` (see `Object::from_header`).
        (header.kind.get() == 1).then(|| unsafe { Gc::from_addr(addr) })
    }

    /// The array at `addr`, for a word whose static type is an array or
    /// `Vec`: a range check and the header kind, as [`Self::str_at`] reads
    /// a string, without [`Self::find_object_by_addr`]'s slot search.
    /// `None` for anything else.
    #[inline]
    pub fn array_at(&self, addr: u64) -> Option<Gc<ObjArray>> {
        if addr == 0 || !addr.is_multiple_of(crate::memory::OBJECT_ALIGN) || !self.typed_may_contain(addr) {
            return None;
        }
        // SAFETY: as in `str_at`: an array value's word is a slot start in
        // the slab's mapped range.
        let header = unsafe { &*(addr as *const GcHeader) };
        (header.kind.get() == KIND_ARRAY).then(|| unsafe { Gc::from_addr(addr) })
    }

    /// Classify a raw payload / field word as an object or an immediate.
    #[cfg(test)]
    pub(crate) fn member_of(&self, v: Value) -> Member {
        match self.find_object_by_addr(v.bits()) {
            Some(o) => Member::Object(o),
            None => Member::Value(v),
        }
    }

    /// Write back scratch-buffer values into a live `ObjArray`.
    pub fn update_array_elements(&mut self, addr: u64, values: &[i64]) {
        let Some(Object::Array(mut gc)) = self.find_object_by_addr(addr) else {
            return;
        };
        gc.as_mut().overwrite_prefix(values.iter().map(|&v| Value::from(v)));
    }

    /// Write `bytes` back into the array at `addr`, one byte per element
    /// (an FFI `Bytes` buffer after the call). Extra bytes are dropped.
    pub fn update_array_bytes(&mut self, addr: u64, bytes: &[u8]) {
        let Some(Object::Array(mut gc)) = self.find_object_by_addr(addr) else {
            return;
        };
        gc.as_mut().write_bytes_at(0, bytes);
    }

    /// Overwrite the elements of array `addr` from the start with the
    /// `f32`s in `singles` (extra ones are dropped): a `float *` buffer's
    /// copy written back.
    pub fn update_array_singles(&mut self, addr: u64, singles: &[f32]) {
        let Some(Object::Array(mut gc)) = self.find_object_by_addr(addr) else {
            return;
        };
        let values = singles.iter().map(|&s| Value::from(f64::from(s)));
        gc.as_mut().overwrite_prefix(values);
    }

    /// True if `addr` is a live heap object.
    /// True when `v` could be a heap reference: its address lies in the
    /// slab's mapped range. False proves it is not one.
    #[inline]
    pub fn may_be_ref(&self, v: Value) -> bool {
        let addr = v.heap_addr();
        addr != 0 && self.typed_may_contain(addr)
    }

    pub fn contains_addr(&self, addr: u64) -> bool {
        self.find_object_by_addr(addr).is_some()
    }

}

impl Drop for Heap {
    fn drop(&mut self) {
        // Drop payloads in place; the slab (and its free lists) goes away
        // next, so slots are not returned and nothing is collected first.
        if counting::rc::rc_leaks_shown() {
            self.report_leaks();
        }
        let mut cur = super::slab::SlotCursor::default();
        while let Some(addr) = self.slab.next_slot(&mut cur) {
            if let Some(object) = unsafe { Object::from_header(addr) } {
                self.counts.alloc_bytes -= object.size();
                self.counts.live_count -= 1;
                unsafe { object.recycle_payload() };
            }
        }

        debug_assert_eq!(0, self.counts.alloc_bytes);
    }
}

impl<'a> IntoIterator for &'a Heap {
    type Item = Object;

    type IntoIter = HeapIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.objects()
    }
}

/// An iterator through all currently allocated objects (slab slots whose
/// header is live).
pub struct HeapIter<'a> {
    slab: &'a super::slab::Slab,
    cur: super::slab::SlotCursor,
}

impl Iterator for HeapIter<'_> {
    type Item = Object;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(addr) = self.slab.next_slot(&mut self.cur) {
            if let Some(obj) = unsafe { Object::from_header(addr) } {
                return Some(obj);
            }
        }
        None
    }
}

#[cfg(debug_assertions)]
use std::fmt::Debug;

use std::{
    cell::Cell,
    error, fmt, mem,
    ops::{self, Deref},
};

pub type RefString = Gc<ObjString>;
pub type RefInstance = Gc<ObjInstance>;
pub type RefEnum = Gc<ObjEnum>;
pub type RefLibrary = Gc<ObjLibrary>;
pub type RefCoroutine = Gc<ObjCoroutine>;

/// State byte read by native code immediately after a successful resume.
pub const CORO_STATE_OFFSET: i32 =
    (std::mem::offset_of!(GcData<ObjCoroutine>, data) + std::mem::offset_of!(ObjCoroutine, state)) as i32;

/// Lifecycle of a heap-allocated coroutine.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoroState {
    /// Created but never resumed, or suspended at a `yield`.
    Suspended,
    /// Body returned. Further resumes panic.
    Done,
}

/// An enumeration of all potential errors that occur when working with objects.
#[derive(Debug)]
pub enum Error {
    InvalidCast,
}

impl error::Error for Error {}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCast => write!(f, "Invalid cast."),
        }
    }
}

pub type RefRoot = Gc<ObjRoot>;
pub type RefWeak = Gc<ObjWeak>;
pub type RefFn = Gc<ObjFn>;
pub type RefStream = Gc<ObjStream>;
pub type RefThread = Gc<ObjThread>;
pub type RefSender = Gc<ObjSender>;
pub type RefReceiver = Gc<ObjReceiver>;
pub type RefThreadMutex = Gc<ObjThreadMutex>;
pub type RefRwLock = Gc<ObjRwLock>;

/// Kind of host-backed IO stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    Stdin,
    Stdout,
    Stderr,
    File,
    Tcp,
    TcpListener,
    /// Datagram socket (`io::net::udp::bind` / `connect`).
    Udp,
    /// A file or socket stream a `thread::spawn` worker read from a static
    /// of its spawner: the handle stays with the spawner, so using it in
    /// the worker panics (#1684).
    Unsent,
}

#[derive(Clone, Copy)]
pub enum Object {
    String(RefString),
    Instance(RefInstance),
    Enum(RefEnum),
    Library(RefLibrary),
    Array(crate::memory::Gc<ObjArray>),
    Coroutine(RefCoroutine),
    /// Strong GC pin: marks `payload` while this handle is reachable.
    Root(RefRoot),
    /// Non-rooting handle; cleared when the referent is unmarked.
    Weak(RefWeak),
    Fn(RefFn),
    Stream(RefStream),
    Thread(RefThread),
    Sender(RefSender),
    Receiver(RefReceiver),
    Mutex(RefThreadMutex),
    RwLock(RefRwLock),
}

/// What [`Object::visit_slots`] calls for each slot that may hold a
/// reference: a raw word with its kind (`common::WORD_*`), or a typed
/// member. Implementations mark their methods `#[inline(always)]`: a walk
/// calls them from every arm, and the mark and nursery paths are hot.
pub(crate) trait SlotVisitor {
    fn word(&mut self, v: &Value, kind: u8);
    fn member(&mut self, m: &Member);
}

/// The one walk of an object's slots, behind [`Object::visit_slots`] (reads)
/// and [`Object::visit_slots_mut`] (rewrites). It says which words of each
/// kind of object may hold a reference and how sure that is:
///
/// - instance slots and enum payload (tuple) words: every word, with the
///   kind its class row or construction site recorded (scalars included);
/// - array words, when [`ObjArray::may_hold_refs`]: a word array's words
///   with its element kind, a lane array's pointer lanes only;
/// - coroutine words: [`common::WORD_POINTER`] where `saved_live_mask`
///   names them, [`common::WORD_UNKNOWN`] where there is no mask;
/// - closure captures: [`common::WORD_UNKNOWN`]; `Root` payloads
///   and closure dicts: members.
///
/// The two expansions differ only in how they borrow the payloads.
macro_rules! walk_slots {
    ($obj:expr, $heap:expr, $f:expr, $get:ident, $slice:ident, $gc_words:ident, $iter:ident $(, $m:tt)?) => {{
        let f = $f;
        match $obj {
            Object::Instance(i) => {
                let inst = i.$get();
                let mut kinds = common::ClassSlotKinds::new($heap.class_field_kinds(inst.type_id), inst.storage.as_slice().len())
                    .with_own(inst.storage.kinds());
                let slots = & $($m)? *inst.storage.$slice();
                for i in 0..slots.len() {
                    let kind = kinds.next_kind(slots);
                    f.word(& $($m)? slots[i], kind);
                }
            }
            Object::Enum(e) => {
                let payload = & $($m)? e.$get().payload;
                let kinds = payload.kinds();
                for (i, v) in payload.$slice().$iter().enumerate() {
                    f.word(v, common::packed_word_kind(kinds, i));
                }
            }
            Object::Array(a) => {
                let a = a.$get();
                if !a.holds_no_refs() {
                    let (k, mask, kind) = (a.lanes(), a.tag_mask, a.gc_elem_kind());
                    if let Some(words) = a.$gc_words() {
                        if k > 1 {
                            for i in 0..words.len() {
                                if ObjArray::lane_pointer(words, k, mask, i) {
                                    f.word(& $($m)? words[i], common::WORD_POINTER);
                                }
                            }
                        } else {
                            for v in words.$iter() {
                                f.word(v, kind);
                            }
                        }
                    }
                }
            }
            Object::Coroutine(c) => {
                let coro = c.$get();
                let mask = coro.saved_live_mask;
                for (i, v) in coro.saved_stack.$iter().enumerate() {
                    let masked = mask != 0 && i < 64;
                    if masked && mask & (1u64 << i) == 0 {
                        continue;
                    }
                    f.word(v, if masked { common::WORD_POINTER } else { common::WORD_UNKNOWN });
                }
            }
            Object::Root(r) => {
                if let Some(m) = & $($m)? r.$get().payload {
                    f.member(m);
                }
            }
            Object::Fn(func) => {
                let func = func.$get();
                let kinds = func.word_kinds;
                for (i, v) in func.captures.$iter().chain(func.captured_args.$iter()).enumerate() {
                    f.word(v, common::packed_word_kind(kinds, i));
                }
                for m in func.dicts.$iter().flatten().flatten() {
                    f.member(m);
                }
            }
            Object::String(_)
            | Object::Library(_)
            | Object::Weak(_)
            | Object::Stream(_)
            | Object::Thread(_)
            | Object::Sender(_)
            | Object::Receiver(_)
            | Object::Mutex(_)
            | Object::RwLock(_) => {}
        }
    }};
}

impl Object {
    /// Every kind starts with the `repr(C)` [`GcHeader`].
    #[inline]
    fn header(&self) -> &GcHeader {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        unsafe { &*(self.addr() as *const GcHeader) }
    }

    /// Mark the current object reference and put it in `grey_objects` if its has not been marked.
    #[inline]
    pub fn mark(&self, grey_objects: &mut Vec<Self>) {
        let header = self.header();
        if !header.flag(FLAG_MARKED) {
            header.set_flag(FLAG_MARKED, true);
            grey_objects.push(*self);
        }
    }

    /// Unmark the object.
    #[inline]
    pub fn unmark(&self) {
        self.header().set_flag(FLAG_MARKED, false);
    }

    #[must_use]
    #[inline]
    pub fn is_marked(&self) -> bool {
        self.header().flag(FLAG_MARKED)
    }

    /// Call `f` on each slot of `self` that may hold a reference
    /// ([`walk_slots`]).
    #[inline]
    pub(crate) fn visit_slots(&self, heap: &Heap, f: &mut impl SlotVisitor) {
        walk_slots!(self, heap, f, as_ref, as_slice, gc_words, iter)
    }

    /// Every heap reference `self` holds, with whether the word is precise.
    ///
    /// Precise: `Member::Object` fields, words a class row, construction
    /// site or element kind records as pointers, and coroutine stack words
    /// named by a nonzero `saved_live_mask`. Everything else is a raw
    /// `Value` word that is traced by address lookup and may be an immediate
    /// (unknown-kind words, closure captures, unmasked coroutine words,
    /// `Member::Value` fields): a moving collector cannot rewrite those
    /// (`docs/internals/gc-evacuation.md`). Not on the mark path.
    /// The addresses of the objects this one names through precise
    /// pointer words, for an early free's walk (#2881): a precise word
    /// always names a live object, so unlike [`Self::for_each_reference`]
    /// no word is looked up in the slab, only range-checked.
    pub(crate) fn precise_children(&self, heap: &Heap, out: &mut Vec<u64>) {
        struct Precise<'a> {
            lo: u64,
            hi: u64,
            out: &'a mut Vec<u64>,
        }
        impl SlotVisitor for Precise<'_> {
            #[inline(always)]
            fn word(&mut self, &v: &Value, kind: u8) {
                if kind == common::WORD_POINTER {
                    let addr = v.heap_addr();
                    if addr >= self.lo && addr < self.hi {
                        self.out.push(addr);
                    }
                }
            }

            #[inline(always)]
            fn member(&mut self, m: &Member) {
                if let Member::Object(o) = m {
                    self.out.push(o.addr());
                }
            }
        }
        let (lo, hi) = heap.slab.bounds();
        self.visit_slots(heap, &mut Precise { lo, hi, out });
    }

    pub fn for_each_reference(&self, heap: &Heap, visit: &mut dyn FnMut(u64, bool)) {
        struct Tracer<'a, 'v> {
            heap: &'a Heap,
            visit: &'v mut dyn FnMut(u64, bool),
        }
        impl Tracer<'_, '_> {
            #[inline(always)]
            fn resolve(&mut self, v: Value, precise: bool) {
                let addr = v.heap_addr();
                if addr != 0 && self.heap.find_object_by_addr(addr).is_some() {
                    (self.visit)(addr, precise);
                }
            }
        }
        impl SlotVisitor for Tracer<'_, '_> {
            #[inline(always)]
            fn word(&mut self, &v: &Value, kind: u8) {
                if kind != common::WORD_SCALAR {
                    self.resolve(v, kind == common::WORD_POINTER);
                }
            }

            #[inline(always)]
            fn member(&mut self, m: &Member) {
                match m {
                    Member::Object(o) => (self.visit)(o.addr(), true),
                    Member::Value(v) => self.resolve(*v, false),
                }
            }
        }
        self.visit_slots(heap, &mut Tracer { heap, visit });
    }

    /// [`Self::for_each_reference`] limited to the objects of `heap`'s own
    /// slab, which it tests with no lookup of another heap's: the marking
    /// walk that shares a value with another thread (B2.3) goes no further.
    pub(crate) fn for_each_own_reference(&self, heap: &Heap, visit: &mut dyn FnMut(Object)) {
        struct Own<'a, 'v> {
            heap: &'a Heap,
            visit: &'v mut dyn FnMut(Object),
        }
        impl Own<'_, '_> {
            #[inline(always)]
            fn resolve(&mut self, addr: u64) {
                if addr != 0
                    && self.heap.owns_slot(addr)
                    // SAFETY: an object slot of this heap that a live object names.
                    && let Some(o) = unsafe { Object::from_header(addr) }
                {
                    (self.visit)(o);
                }
            }
        }
        impl SlotVisitor for Own<'_, '_> {
            #[inline(always)]
            fn word(&mut self, &v: &Value, kind: u8) {
                if kind != common::WORD_SCALAR {
                    self.resolve(v.heap_addr());
                }
            }

            #[inline(always)]
            fn member(&mut self, m: &Member) {
                match m {
                    Member::Object(o) => self.resolve(o.addr()),
                    Member::Value(v) => self.resolve(v.heap_addr()),
                }
            }
        }
        self.visit_slots(heap, &mut Own { heap, visit });
    }

    /// Header nursery bits ([`GEN_YOUNG`] and friends).
    #[inline]
    pub(crate) fn generation(&self) -> u8 {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        unsafe { &*(self.addr() as *const GcHeader) }.generation.get()
    }

    /// Whether another thread's heap may name this object ([`FLAG_XHEAP`]).
    #[inline]
    pub fn is_xheap(&self) -> bool {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        unsafe { &*(self.addr() as *const GcHeader) }.flag(FLAG_XHEAP)
    }

    /// Mark this object reachable from another thread's heap
    /// ([`FLAG_XHEAP`]), before any other thread can see it.
    #[inline]
    pub fn set_xheap(&self) {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        unsafe { &*(self.addr() as *const GcHeader) }.set_flag(FLAG_XHEAP, true);
    }

    /// Take [`FLAG_XHEAP`] off again: no other thread's heap can name the
    /// object any more ([`Heap::cow_reclaim`]).
    #[inline]
    pub(crate) fn clear_xheap(&self) {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        unsafe { &*(self.addr() as *const GcHeader) }.set_flag(FLAG_XHEAP, false);
    }

    /// Copy-on-write: whether a second place may name this object.
    #[inline]
    pub fn is_shared(&self) -> bool {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        unsafe { &*(self.addr() as *const GcHeader) }.flag(FLAG_SHARED)
    }

    /// This object as a tuple: an enum object of [`common::PRODUCT_TAG`].
    #[inline]
    pub fn as_tuple(self) -> Option<RefEnum> {
        match self {
            Self::Enum(e) if e.as_ref().is_tuple() => Some(e),
            _ => None,
        }
    }

    /// Whether this object's `drop` has been claimed.
    #[inline]
    pub fn is_finalized(&self) -> bool {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        unsafe { &*(self.addr() as *const GcHeader) }.flag(FLAG_FINALIZED)
    }

    /// Claim this object's `drop`: `false` when it was claimed already.
    #[inline]
    pub fn claim_finalizer(&self) -> bool {
        // SAFETY: as in `is_finalized`.
        !unsafe { &*(self.addr() as *const GcHeader) }.replace_flag(FLAG_FINALIZED, true)
    }

    #[inline]
    pub(crate) fn set_shared(&self) {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        unsafe { &*(self.addr() as *const GcHeader) }.set_flag(FLAG_SHARED, true);
    }

    /// Whether a `gc::weak` handle names this object ([`FLAG_WEAK_TARGET`]).
    #[inline]
    pub fn is_weak_target(&self) -> bool {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        unsafe { &*(self.addr() as *const GcHeader) }.flag(FLAG_WEAK_TARGET)
    }

    /// Note that a `gc::weak` handle names this object ([`Self::is_weak_target`]).
    #[inline]
    pub fn set_weak_target(&self) {
        // SAFETY: as in `is_weak_target`.
        unsafe { &*(self.addr() as *const GcHeader) }.set_flag(FLAG_WEAK_TARGET, true);
    }

    /// Copy-on-write: whether a name writes this object in place without a
    /// test while it is pinned, so a share hands out a copy of it instead
    /// of marking it ([`Heap::cow_share`]).
    #[inline]
    pub fn is_pinned(&self) -> bool {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        unsafe { &*(self.addr() as *const GcHeader) }.flag(FLAG_PINNED)
    }

    /// Set or clear the pin ([`Self::is_pinned`]): [`FLAG_PINNED`] at
    /// [`HEADER_FLAGS_OFFSET`], which native code's `CowPin` / `CowUnpin`
    /// write the same way.
    #[inline]
    pub fn set_pinned(&self, on: bool) {
        // SAFETY: every kind shares the `repr(C)` header at the slot start.
        unsafe { &*(self.addr() as *const GcHeader) }.set_flag(FLAG_PINNED, on);
    }

    /// Point every word of this instance's slots or array's elements that
    /// names `from` at `to` instead ([`Heap::cow_copy`]: a pinned child's
    /// copy in a fresh copy of its holder). Writes go through the
    /// payload's barrier.
    fn replace_reference(&self, from: u64, to: Value) {
        match self {
            Self::Instance(gc) => {
                let hits: Vec<usize> = gc.as_ref().storage.as_slice().iter().enumerate().filter(|(_, v)| v.heap_addr() == from).map(|(i, _)| i).collect();
                let mut gc = *gc;
                for i in hits {
                    gc.as_mut().set_slot(i, to);
                }
            }
            Self::Array(gc) => {
                let hits: Vec<usize> = (0..gc.as_ref().word_count()).filter(|&i| gc.as_ref().word_at(i).is_some_and(|v| v.heap_addr() == from)).collect();
                let mut gc = *gc;
                for i in hits {
                    gc.as_mut().set_word_at(i, to);
                }
            }
            _ => {}
        }
    }

    #[must_use]
    #[inline]
    pub fn addr(&self) -> u64 {
        each_kind!(self, r => r.as_ptr() as u64)
    }

    /// The header kind byte. 5 (a tuple, now an enum object of
    /// [`common::PRODUCT_TAG`]), 8 (a boxed scalar) and 11 are free; no kind
    /// takes them, so a stale number never reads as another kind.
    fn kind(self) -> u8 {
        match self {
            Self::String(_) => 1,
            Self::Instance(_) => KIND_INSTANCE,
            Self::Enum(_) => KIND_ENUM,
            Self::Library(_) => 4,
            Self::Array(_) => 6,
            Self::Coroutine(_) => 7,
            Self::Root(_) => 9,
            Self::Weak(_) => 10,
            Self::Fn(_) => 12,
            Self::Stream(_) => 13,
            Self::Thread(_) => 14,
            Self::Sender(_) => 15,
            Self::Receiver(_) => 16,
            Self::Mutex(_) => 17,
            Self::RwLock(_) => 18,
        }
    }

    /// Drop the payload and poison `kind = 0`. Slot memory stays mapped.
    unsafe fn recycle_payload(self) {
        each_kind!(self, r => unsafe { r.recycle() })
    }

    /// Rebuild a typed handle from a live allocation. The address must be a
    /// current [`Heap::alloc`] result (non-moving); kind is the header byte.
    pub(crate) unsafe fn from_header(addr: u64) -> Option<Self> {
        let header = unsafe { &*(addr as *const GcHeader) };
        Some(match header.kind.get() {
            KIND_STRING => Self::String(unsafe { Gc::from_addr(addr) }),
            KIND_INSTANCE => Self::Instance(unsafe { Gc::from_addr(addr) }),
            3 => Self::Enum(unsafe { Gc::from_addr(addr) }),
            4 => Self::Library(unsafe { Gc::from_addr(addr) }),
            KIND_ARRAY => Self::Array(unsafe { Gc::from_addr(addr) }),
            7 => Self::Coroutine(unsafe { Gc::from_addr(addr) }),
            9 => Self::Root(unsafe { Gc::from_addr(addr) }),
            10 => Self::Weak(unsafe { Gc::from_addr(addr) }),
            12 => Self::Fn(unsafe { Gc::from_addr(addr) }),
            13 => Self::Stream(unsafe { Gc::from_addr(addr) }),
            14 => Self::Thread(unsafe { Gc::from_addr(addr) }),
            15 => Self::Sender(unsafe { Gc::from_addr(addr) }),
            16 => Self::Receiver(unsafe { Gc::from_addr(addr) }),
            17 => Self::Mutex(unsafe { Gc::from_addr(addr) }),
            18 => Self::RwLock(unsafe { Gc::from_addr(addr) }),
            _ => return None,
        })
    }
}

impl GcSized for Object {
    const BORN: Born = Born::Decide;
    fn size(&self) -> usize {
        each_kind!(self, r => r.size())
    }
}

impl fmt::Display for Object {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::String(s) => write!(f, "{}", s.as_ref()),
            Self::Instance(_) => write!(f, "0x{:08x}", self.addr()),
            Self::Enum(e) if e.as_ref().is_tuple() => write!(f, "{}", e.as_ref()),
            Self::Enum(_) => write!(f, "0x{:08x}", self.addr()),
            Self::Library(_) => write!(f, "0x{:08x}", self.addr()),
            Self::Array(a) => write!(f, "{}", a.as_ref()),
            Self::Coroutine(c) => write!(f, "{}", c.as_ref()),
            Self::Root(_) => write!(f, "<root 0x{:08x}>", self.addr()),
            Self::Weak(_) => write!(f, "<weak 0x{:08x}>", self.addr()),
            Self::Fn(_) => write!(f, "<fn 0x{:08x}>", self.addr()),
            Self::Stream(_) => write!(f, "<stream 0x{:08x}>", self.addr()),
            Self::Thread(_) => write!(f, "<thread 0x{:08x}>", self.addr()),
            Self::Sender(_) => write!(f, "<sender 0x{:08x}>", self.addr()),
            Self::Receiver(_) => write!(f, "<receiver 0x{:08x}>", self.addr()),
            Self::Mutex(_) => write!(f, "<mutex 0x{:08x}>", self.addr()),
            Self::RwLock(_) => write!(f, "<rwlock 0x{:08x}>", self.addr()),
        }
    }
}

impl Object {
}

/// How a moving collector may treat a root (`docs/internals/gc-evacuation.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootKind {
    /// A word the runtime knows is a heap reference; could be rewritten.
    Precise,
    /// A word that may be an immediate (conservative frame, static); the
    /// object it hits must not move.
    Ambiguous,
    /// Keyed by address outside the heap (FFI library handles); never moves.
    Pinned,
}

#[derive(Clone, Copy)]
pub enum Member {
    Value(Value),
    Object(Object),
}

/// Max typed field count stored inside [`ObjInstance`] without a Rust `Vec`:
/// the inline width of the store every product object shares
/// ([`EnumPayload`]).
pub const INSTANCE_INLINE_FIELDS: usize = ENUM_INLINE_ARITY;

/// Max field count of a *wide* instance: past [`INSTANCE_INLINE_FIELDS`],
/// its words sit in the tail of a larger slot of their own class
/// ([`ObjInstance::wide_layout`]), not in a heap buffer, so it costs no
/// `malloc` and native code allocates it inline. Wider ones spill.
pub const INSTANCE_WIDE_FIELDS: usize = 8;

/// `type_id` first, so the slots sit at the offset of an [`ObjEnum`]'s
/// payload: one inline read serves both ([`product_slots`]).
#[repr(C)]
pub struct ObjInstance {
    /// Compile-time class identity (`0` = none).
    pub type_id: u32,
    /// The fields' words. Their kinds come from the class row; the store's
    /// own packed kinds are those of the slots the row leaves unknown
    /// (generic fields), from the type arguments where the instance was
    /// made (`common::ClassSlotKinds::with_own`).
    storage: EnumPayload,
}

impl Default for ObjInstance {
    fn default() -> Self {
        Self {
            storage: EnumPayload::empty(),
            type_id: 0,
        }
    }
}

impl ObjInstance {
    /// `nfields` dense slots, zeroed. Counts ≤ [`INSTANCE_INLINE_FIELDS`]
    /// stay in the header; larger spill.
    #[must_use]
    pub fn with_type_id_and_fields(type_id: u32, nfields: usize) -> Self {
        Self {
            storage: EnumPayload::zeros(nfields),
            type_id,
        }
    }

    /// Named read of a typed slot by its known name.
    pub fn get(&self, key: RefString) -> Option<Value> {
        let slot = common::range_heap_field_slot(self.type_id, &key.as_ref().data)?;
        self.slot(slot)
    }

    pub fn slot(&self, index: usize) -> Option<Value> {
        self.storage.as_slice().get(index).copied()
    }

    pub fn set_slot(&mut self, index: usize, value: Value) {
        if let Some(slot) = self.storage.as_mut_slice().get_mut(index) {
            *slot = value;
        }
    }

    pub fn slot_len(&self) -> usize {
        self.storage.as_slice().len()
    }

    /// Packed kinds of the slots the class row leaves unknown, by slot.
    #[inline]
    pub fn own_kinds(&self) -> common::PackedKinds {
        self.storage.kinds()
    }

    /// `self` with own slot kinds `k` ([`Self::own_kinds`]).
    #[must_use]
    pub fn with_own_kinds(self, k: common::PackedKinds) -> Self {
        Self { storage: self.storage.with_kinds(k), type_id: self.type_id }
    }

    /// Add own slot kinds `k` to those recorded (`vec_stamp`).
    #[inline]
    pub fn add_own_kinds(&mut self, k: common::PackedKinds) {
        self.storage.add_kinds(k);
    }

    pub fn slots(&self) -> &[Value] {
        self.storage.as_slice()
    }

    /// True when typed fields live in the object header (no spill `Vec`).
    #[inline]
    pub fn slots_are_inline(&self) -> bool {
        self.storage.is_inline()
    }

    #[must_use]
    pub fn with_slots(type_id: u32, slots: Vec<Value>) -> Self {
        Self {
            storage: EnumPayload::from_vec(slots),
            type_id,
        }
    }
}

impl ObjInstance {
    /// The slot of a wide instance ([`INSTANCE_WIDE_FIELDS`]): an
    /// instance's, then room for its words.
    #[must_use]
    pub fn wide_layout() -> Layout {
        let base = Layout::new::<GcData<Self>>();
        Layout::from_size_align(base.size() + INSTANCE_WIDE_FIELDS * size_of::<Value>(), base.align()).expect("a wide slot's layout")
    }

    /// Whether it takes a wide slot: more fields than fit inline, few
    /// enough for the slot's tail.
    #[inline]
    fn is_wide(&self) -> bool {
        let n = self.storage.as_slice().len();
        !self.storage.is_inline() && n > INSTANCE_INLINE_FIELDS && n <= INSTANCE_WIDE_FIELDS
    }

    /// Whether its words sit in its slot's tail ([`Self::wide_layout`]).
    #[inline]
    pub fn slots_trail(&self) -> bool {
        self.storage.is_trailing()
    }
}

impl GcSized for ObjInstance {
    const BORN: Born = Born::Decide;
    const NURSERY: bool = true;

    fn finalizer_type_id(&self) -> Option<u32> {
        Some(self.type_id)
    }

    fn size(&self) -> usize {
        // Inline slots live in the object; a spill `Vec` is extra, and so
        // is a wide slot's tail.
        let tail = if self.storage.is_trailing() { INSTANCE_WIDE_FIELDS } else { 0 };
        std::mem::size_of::<Self>() + (self.storage.spill_capacity() + tail) * std::mem::size_of::<Value>()
    }

    fn slot_layout(&self) -> Layout {
        if self.is_wide() || self.storage.is_trailing() { Self::wide_layout() } else { Layout::new::<GcData<Self>>() }
    }

    unsafe fn settle(slot: NonNull<GcData<Self>>) {
        // SAFETY: the caller's: a slot of `slot_layout`, written.
        let data = unsafe { &mut (*slot.as_ptr()).data };
        if data.is_wide() {
            // SAFETY: a wide slot has room for the words past the instance.
            unsafe { data.storage.trail(slot.cast::<u8>().add(size_of::<GcData<Self>>()).cast::<Value>()) };
        }
    }
}

/// Max payload arity stored inside [`ObjEnum`] without a Rust `Vec`.
///
/// Payload words are raw [`Value`]s (the GC resolves them through the slab),
/// so four fit where two tagged [`Member`]s used to; larger variants spill.
pub const ENUM_INLINE_ARITY: usize = 4;

/// The fixed-slot store of every product object: a variant's payload, a
/// tuple's items ([`ObjEnum`]) and an instance's fields ([`ObjInstance`]).
/// Inline words up to [`ENUM_INLINE_ARITY`], else a `Vec`.
#[repr(C)]
pub struct EnumPayload {
    inner: EnumPayloadInner,
}

/// `repr(u8)`: fixed layout, so native code fills an inline payload in
/// place ([`InlineLayout`]).
#[repr(u8)]
enum EnumPayloadInner {
    /// `kinds`: packed word kinds (`common::packed_word_kind`), in padding.
    Inline {
        len: u8,
        kinds: common::PackedKinds,
        slots: [Value; ENUM_INLINE_ARITY],
    },
    /// Words past the inline width: a heap buffer the payload owns
    /// (`cap` its capacity), or, `cap == 0`, the tail of a wide
    /// instance's own slot ([`INSTANCE_WIDE_FIELDS`], [`EnumPayload::trail`]),
    /// which goes with the slot.
    Spill {
        ptr: NonNull<Value>,
        len: usize,
        cap: usize,
        kinds: common::PackedKinds,
    },
}

// SAFETY: a spill's words are its own (a buffer it owns, or its object's
// slot tail), as a `Vec<Value>`'s would be.
unsafe impl Send for EnumPayload {}
// SAFETY: as above.
unsafe impl Sync for EnumPayload {}

impl Drop for EnumPayload {
    fn drop(&mut self) {
        if let EnumPayloadInner::Spill { ptr, len, cap, .. } = self.inner
            && cap != 0
        {
            // SAFETY: an owned spill is a `Vec`'s parts ([`Self::from_vec`]).
            drop(unsafe { RawBuf::from_raw_parts_in(ptr.as_ptr(), len, cap, super::ByteAllocator) });
        }
    }
}

impl EnumPayload {
    /// An inline store's words go (they own nothing): it reads empty.
    #[inline(always)]
    fn clear_inline(&mut self) {
        if let EnumPayloadInner::Inline { len, kinds, .. } = &mut self.inner {
            *len = 0;
            *kinds = 0;
        }
    }

    /// Empty payload (arity-0). Immortal unit enums use this, not a `Vec`.
    #[inline]
    pub fn empty() -> Self {
        Self {
            inner: EnumPayloadInner::Inline {
                len: 0,
                kinds: 0,
                slots: [Value::default(); ENUM_INLINE_ARITY],
            },
        }
    }

    /// `n` zero words: an instance's fields before their stores.
    pub fn zeros(n: usize) -> Self {
        if n <= ENUM_INLINE_ARITY {
            Self {
                inner: EnumPayloadInner::Inline {
                    len: n as u8,
                    kinds: 0,
                    slots: [Value::from(0i64); ENUM_INLINE_ARITY],
                },
            }
        } else {
            Self::from_vec(vec![Value::from(0i64); n])
        }
    }

    /// Unary payload without a heap `Vec` (Option/Result).
    #[inline]
    pub fn one(v: Value) -> Self {
        let mut slots = [Value::default(); ENUM_INLINE_ARITY];
        slots[0] = v;
        Self {
            inner: EnumPayloadInner::Inline {
                len: 1,
                kinds: 0,
                slots,
            },
        }
    }

    /// Arity-2 payload without a heap `Vec` (`Tree::Node`).
    #[inline]
    pub fn two(a: Value, b: Value) -> Self {
        let mut slots = [Value::default(); ENUM_INLINE_ARITY];
        slots[0] = a;
        slots[1] = b;
        Self {
            inner: EnumPayloadInner::Inline {
                len: 2,
                kinds: 0,
                slots,
            },
        }
    }

    /// Build from declaration-order words; spills past the inline cap.
    pub fn from_slice(words: &[Value]) -> Self {
        if words.len() <= ENUM_INLINE_ARITY {
            let mut slots = [Value::default(); ENUM_INLINE_ARITY];
            slots[..words.len()].copy_from_slice(words);
            Self {
                inner: EnumPayloadInner::Inline {
                    len: words.len() as u8,
                    kinds: 0,
                    slots,
                },
            }
        } else {
            Self::spill(words.to_vec())
        }
    }

    /// Own `words` as a spill.
    fn spill(words: Vec<Value>) -> Self {
        let mut words = std::mem::ManuallyDrop::new(rawbuf::from_vec(words));
        let (len, cap) = (words.len(), words.capacity());
        // SAFETY: a `Vec`'s pointer is never null.
        let ptr = unsafe { NonNull::new_unchecked(words.as_mut_ptr()) };
        debug_assert!(cap != 0, "a spill holds words");
        Self {
            inner: EnumPayloadInner::Spill { ptr, len, cap, kinds: 0 },
        }
    }

    /// Build from owned words; spills only when `words.len()` exceeds the cap.
    pub fn from_vec(words: Vec<Value>) -> Self {
        if words.len() <= ENUM_INLINE_ARITY {
            Self::from_slice(&words)
        } else {
            Self::spill(words)
        }
    }

    #[inline]
    fn as_slice(&self) -> &[Value] {
        match &self.inner {
            EnumPayloadInner::Inline { len, slots, .. } => &slots[..*len as usize],
            // SAFETY: a spill's `len` words at `ptr` are its own.
            EnumPayloadInner::Spill { ptr, len, .. } => unsafe { std::slice::from_raw_parts(ptr.as_ptr(), *len) },
        }
    }

    /// Payload words for in-place reference rewrites (evacuation).
    fn as_mut_slice(&mut self) -> &mut [Value] {
        match &mut self.inner {
            EnumPayloadInner::Inline { len, slots, .. } => &mut slots[..*len as usize],
            // SAFETY: as [`Self::as_slice`].
            EnumPayloadInner::Spill { ptr, len, .. } => unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), *len) },
        }
    }

    /// Packed word kinds of the first words (`common::packed_word_kind`).
    #[inline]
    pub fn kinds(&self) -> common::PackedKinds {
        match &self.inner {
            EnumPayloadInner::Inline { kinds, .. } | EnumPayloadInner::Spill { kinds, .. } => {
                *kinds
            }
        }
    }

    /// Record the construction site's word kinds.
    #[inline]
    pub fn with_kinds(mut self, k: common::PackedKinds) -> Self {
        match &mut self.inner {
            EnumPayloadInner::Inline { kinds, .. } | EnumPayloadInner::Spill { kinds, .. } => {
                *kinds = k;
            }
        }
        self
    }

    /// Add word kinds `k` (packed, as [`Self::with_kinds`]) to those the
    /// construction site recorded: a shared body's, for a type parameter's
    /// words (`vec_stamp`).
    #[inline]
    pub fn add_kinds(&mut self, k: common::PackedKinds) {
        match &mut self.inner {
            EnumPayloadInner::Inline { kinds, .. } | EnumPayloadInner::Spill { kinds, .. } => {
                *kinds |= k;
            }
        }
    }

    /// True when payload lives in the object header (no spill `Vec`).
    #[inline]
    pub fn is_inline(&self) -> bool {
        matches!(self.inner, EnumPayloadInner::Inline { .. })
    }

    /// Words of the heap buffer a spill owns (`0`: inline, or in its
    /// object's slot).
    fn spill_capacity(&self) -> usize {
        match &self.inner {
            EnumPayloadInner::Inline { .. } => 0,
            EnumPayloadInner::Spill { cap, .. } => *cap,
        }
    }

    /// Whether the words sit in the tail of their object's slot ([`Self::trail`]).
    #[inline]
    fn is_trailing(&self) -> bool {
        matches!(self.inner, EnumPayloadInner::Spill { cap: 0, .. })
    }

    /// Move an owned spill's words to `tail`, the rest of a wide slot,
    /// and free its buffer.
    ///
    /// # Safety
    /// `tail` has room for the words and lives as long as the payload.
    unsafe fn trail(&mut self, tail: NonNull<Value>) {
        if let EnumPayloadInner::Spill { ptr, len, cap, .. } = &mut self.inner
            && *cap != 0
        {
            // SAFETY: the caller's; an owned spill is a `Vec`'s parts.
            unsafe {
                ptr::copy_nonoverlapping(ptr.as_ptr(), tail.as_ptr(), *len);
                drop(RawBuf::from_raw_parts_in(ptr.as_ptr(), 0, *cap, super::ByteAllocator));
            }
            *ptr = tail;
            *cap = 0;
        }
    }
}

impl From<Vec<Value>> for EnumPayload {
    fn from(words: Vec<Value>) -> Self {
        Self::from_vec(words)
    }
}

impl ops::Deref for EnumPayload {
    type Target = [Value];

    #[inline]
    fn deref(&self) -> &[Value] {
        self.as_slice()
    }
}

impl<'a> IntoIterator for &'a EnumPayload {
    type Item = &'a Value;
    type IntoIter = std::slice::Iter<'a, Value>;

    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

/// Heap-allocated enum variant (`tag` + inline-or-spill word payload).
#[repr(C)]
pub struct ObjEnum {
    pub tag: u32,
    /// Finalizer key for an enum with `fn drop()` (`TagEnumType`); `0` = none.
    /// Unit variants are shared immortals and are never tagged.
    pub type_id: u32,
    pub payload: EnumPayload,
}

impl ObjEnum {
    pub fn new(tag: u32, payload: EnumPayload) -> Self {
        Self {
            tag,
            payload,
            type_id: 0,
        }
    }

    /// A tuple of `elements`, `kinds` their packed word kinds: a product,
    /// an enum object of [`common::PRODUCT_TAG`]. Immutable; up to
    /// [`ENUM_INLINE_ARITY`] words live in the object, wider ones spill.
    #[inline]
    pub fn tuple(elements: &[Value], kinds: common::PackedKinds) -> Self {
        Self::new(common::PRODUCT_TAG, EnumPayload::from_slice(elements).with_kinds(kinds))
    }

    /// Whether this object is a tuple ([`Self::tuple`]), not a variant.
    #[inline]
    pub fn is_tuple(&self) -> bool {
        self.tag == common::PRODUCT_TAG
    }

    /// A tuple's elements (a variant's payload words).
    #[inline]
    pub fn elements(&self) -> &[Value] {
        &self.payload
    }
}

impl GcSized for ObjEnum {
    const BORN: Born = Born::fixed(RESOURCE_BIRTH[2]);
    const NURSERY: bool = true;

    fn finalizer_type_id(&self) -> Option<u32> {
        Some(self.type_id)
    }

    fn size(&self) -> usize {
        std::mem::size_of::<Self>() + self.payload.spill_capacity() * std::mem::size_of::<Value>()
    }
}

/// The content of a heap-allocated string object.
///
/// The content hash is computed on first use ([`Self::hash_code`]): only
/// intern-table keys and `Hash` on `string` need it, so a string built at
/// runtime (concat, format, `from_bytes`) never pays for a full-length hash.
pub struct ObjString {
    pub data: super::StrData,
    /// `HASH_SET | hash` once computed, 0 before. Atomic (relaxed) because
    /// threads that share the string may hash it concurrently.
    hash: AtomicU64,
}

const HASH_SET: u64 = 1 << 32;
/// The string is (or was) a key of the heap's intern table
/// ([`Heap::intern`], [`Heap::intern_ref`]): its release removes it there.
/// Set only after [`HASH_SET`], so [`ObjString::hash_code`]'s first store
/// never clears it.
const HASH_INTERNED: u64 = 1 << 33;

impl ObjString {
    /// A string whose hash is computed lazily.
    #[must_use]
    pub fn new(data: String) -> Self {
        Self::from_data(data.into())
    }

    pub(crate) fn from_data(data: super::StrData) -> Self {
        Self {
            data,
            hash: AtomicU64::new(0),
        }
    }

    /// `self + tail` (see [`super::StrData::concat`]).
    #[must_use]
    pub fn concat(&self, tail: &str) -> Self {
        Self::from_data(self.data.concat(tail))
    }

    fn with_hash(data: String, hash: u32) -> Self {
        Self {
            data: data.into(),
            hash: AtomicU64::new(HASH_SET | u64::from(hash)),
        }
    }

    /// Whether the intern table took this string as a key: its release
    /// looks it up there, a string that was only hashed (a map key) does not.
    #[inline]
    pub(crate) fn interned(&self) -> bool {
        self.hash.load(Ordering::Relaxed) & HASH_INTERNED != 0
    }

    fn mark_interned(&self) {
        self.hash.fetch_or(HASH_INTERNED, Ordering::Relaxed);
    }

    /// Content hash ([`Self::hash`] of `data`), cached after the first call.
    #[inline]
    pub fn hash_code(&self) -> u32 {
        let cached = self.hash.load(Ordering::Relaxed);
        if cached & HASH_SET != 0 {
            return cached as u32;
        }
        let h = Self::hash(&self.data);
        self.hash.store(HASH_SET | u64::from(h), Ordering::Relaxed);
        h
    }

    /// `s`'s hash under the process's hash seed
    /// ([`crate::hash_seed::hash_bytes`]); native code computes one not
    /// cached yet in place, the same way, and caches it here.
    #[must_use]
    pub fn hash(s: &str) -> u32 {
        crate::hash_seed::hash_bytes(s.as_bytes(), crate::hash_seed::seed())
    }
}

impl GcSized for ObjString {
    const BORN: Born = Born::fixed(RESOURCE_BIRTH[0]);
    const HOLDS_REFS: bool = false;
    /// Bump-allocated, and freed onto its class's intrusive free list,
    /// which native code pops and pushes too (an interned string is old:
    /// [`Heap::intern_ref`]).
    const NURSERY: bool = true;

    fn size(&self) -> usize {
        mem::size_of::<Self>() + self.data.accounted_bytes()
    }
}

impl From<&str> for ObjString {
    fn from(value: &str) -> Self {
        Self::from_data(value.into())
    }
}

use super::{RawBuf, rawbuf};

/// Size a managed vector in physical elements. The caller retains the
/// original allocator and publishes no length change until growth succeeds.
#[inline]
fn growth_extra<T>(buf: &RawBuf<T>, extra: usize, word_push: bool) -> Option<usize> {
    unsafe extern "C" {
        fn coil_bootstrap_rc_vector_capacity(ctx: *const u64, current: u64, request: i64) -> u64;
    }
    let need = buf.len().checked_add(extra)?;
    let required = i64::try_from(need).ok()?;
    let request = if word_push { 0 } else if size_of::<T>() == 1 { -required } else { required };
    // SAFETY: a private, pure scalar function. The capacity is bounded
    // by the live allocation and no pointer or allocator crosses the call.
    let cap = unsafe { coil_bootstrap_rc_vector_capacity(std::ptr::null(), buf.capacity() as u64, request) };
    let cap = usize::try_from(cap).ok()?;
    if cap < need || cap > isize::MAX as usize / size_of::<T>() {
        return None;
    }
    Some(cap - buf.len())
}

#[cold]
#[inline(never)]
fn grow_elements<T>(buf: &mut RawBuf<T>, extra: usize, word_push: bool) {
    let grow = growth_extra(buf, extra, word_push).expect("vector capacity overflow");
    buf.reserve_exact(grow);
}

#[inline]
pub(crate) fn reserve_elements<T>(buf: &mut RawBuf<T>, extra: usize) {
    if extra > buf.capacity() - buf.len() {
        grow_elements(buf, extra, false);
    }
}

#[inline]
fn push_element<T>(buf: &mut RawBuf<T>, value: T, word_push: bool) {
    if let Err(value) = buf.push_within_capacity(value) {
        grow_elements(buf, 1, word_push);
        assert!(buf.push_within_capacity(value).is_ok(), "missing reserved vector slot");
    }
}

/// Element storage of an [`ObjArray`].
///
/// `Bytes` holds one byte per element and is lossless: it only ever holds
/// words whose raw value is `0..=255` (a `byte`, a `bool`, or a small int),
/// and a read widens the byte back to that same word. A store that does not
/// fit (a larger int, a boxed value from a shared generic body, any heap
/// reference) unpacks the array to `Words` first, so the packing is a pure
/// space optimisation and never depends on the static element type.
/// `repr(u8)`: the discriminant is the first byte, so native code tells
/// word storage apart in place ([`array_slots`]).
#[repr(u8)]
enum ArrayData {
    /// One word per element.
    Words(RawBuf<Value>),
    Bytes(RawBuf<u8>),
    /// `k` words per element, element `i` at `words[i * k..][..k]`: a
    /// `Vec` of a two-word type (`Option<int>`, `(int, float)`) keeps
    /// both words in place (`MakeArrayK` stamps it from the element
    /// layout). One-word reads and writes refuse it: only the lane API
    /// below and code that knows the stride touch it.
    /// `k` is [`ObjArray::stride`].
    Lanes { words: RawBuf<Value> },
    /// One `f32` per element (a `Vec<float32>`, stamped
    /// [`common::WORD_F32`]). Lossless like `Bytes`: it holds only words
    /// that are a double whose value an `f32` holds exactly (every
    /// `float32`), and a read widens the single back to that same word.
    Singles(RawBuf<f32>),
}

/// `coil_native_view`'s state for a view (`0`: no view): loads and
/// stores go in place.
pub const VIEW_PLAIN: u64 = 1;

/// `coil_native_view`'s state for a byte array's view (`-2`, below every
/// word view's state): the pointer and length are its packed bytes'. A
/// byte goes in place in either direction; a store of a word that is not
/// a byte takes the helper, which may move the storage to words.
pub const VIEW_BYTES: u64 = -2i64 as u64;

/// `coil_native_view`'s state for an `f32` array's view (`-3`, below every
/// word view's state): the pointer and length are its singles'. A load
/// widens a single in place; a store of a double that is exactly a single
/// goes in place, any other word takes the helper, which may move the
/// storage to words.
pub const VIEW_SINGLES: u64 = -3i64 as u64;

/// The word stored as one byte, when it fits.
#[inline(always)]
fn byte_of(v: Value) -> Option<u8> {
    let raw = v.bits();
    if raw <= u8::MAX as u64 { Some(raw as u8) } else { None }
}

#[inline(always)]
fn word_of(b: u8) -> Value {
    Value::from(i64::from(b))
}

/// The word stored as one `f32`, when the double it holds is exactly an
/// `f32`'s value (bit for bit, so a read gives back the same word).
#[inline(always)]
fn single_of(v: Value) -> Option<f32> {
    let bits = v.bits();
    let s = f64::from_bits(bits) as f32;
    if f64::from(s).to_bits() == bits { Some(s) } else { None }
}

#[inline(always)]
fn word_of_single(s: f32) -> Value {
    Value::from(f64::from(s))
}

/// Element iterator of an [`ObjArray`] (bytes widen to words).
pub enum ArrayIter<'a> {
    Words(std::iter::Copied<std::slice::Iter<'a, Value>>),
    Bytes(std::slice::Iter<'a, u8>),
    Singles(std::slice::Iter<'a, f32>),
}

impl Iterator for ArrayIter<'_> {
    type Item = Value;

    #[inline]
    fn next(&mut self) -> Option<Value> {
        match self {
            Self::Words(it) => it.next(),
            Self::Bytes(it) => it.next().map(|b| word_of(*b)),
            Self::Singles(it) => it.next().map(|s| word_of_single(*s)),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Words(it) => it.size_hint(),
            Self::Bytes(it) => it.size_hint(),
            Self::Singles(it) => it.size_hint(),
        }
    }
}

impl ExactSizeIterator for ArrayIter<'_> {}

/// A `Vec` / array object.
///
/// Elements are words, or packed bytes (see [`ArrayData`]) once the array is
/// stamped [`common::WORD_BYTE`] (`Vec<byte>` / `Vec<bool>`) or built with
/// [`Self::from_bytes`]. Everything outside this type goes through the
/// width-aware API below; only [`Self::words`] / [`Self::bytes`] expose the
/// storage, for fast paths that handle both.
///
/// `may_hold_refs` is false only when the last mark scanned every element,
/// found none that could be a heap reference, and nothing was written since.
/// Marking skips such an array (a live `Vec<int>` of millions of words is
/// scanned once, then costs nothing per collection). Every word write goes
/// through [`Self::push`] / [`Self::set`] / [`Self::store_indexed`] /
/// [`Self::words_mut`], which set the flag with one byte store — no
/// compare on the hot path. Not type-based, so boxed values from a generic
/// shared body are covered too. Packed bytes never hold references, so the
/// flag stays false for them.
pub struct ObjArray {
    data: ArrayData,
    may_hold_refs: bool,
    /// Element word kind (`common::WORD_*`) the array was made with
    /// (`MakeArrayK`, or a copy of such an array). Only `WORD_POINTER` is
    /// ever kept: each element is `0` or an object address, so marking
    /// treats them as precise references. `WORD_BYTE` packs the storage
    /// instead of being kept.
    elem_kind: u8,
    /// Words per element: `k` of a lane array, `1` otherwise.
    stride: u8,
    /// A lane array's pointer tags: element lane 1 is a tag, and lane 0
    /// is a heap reference exactly when bit `tag` is set (`0` for a
    /// product of scalars). Unused by other storage.
    tag_mask: u64,
    /// Storage bytes the heap has counted for this array (see
    /// [`Self::take_resize`]). [`GcSized::size`] reports this, not the live
    /// storage, so a grow or a pack / unpack the heap was not told about
    /// can never make the heap's byte count underflow at sweep.
    accounted: usize,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(mem::size_of::<GcData<ObjArray>>() <= 64);

/// Where native code's inline `ArrayPush` reads and writes an array
/// (`docs/internals/native.md`, "Inline field access"): byte offsets from
/// the object's address, probed from a real array.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ArraySlots {
    /// The header's kind byte and an array's kind.
    pub kind_at: u32,
    pub kind: u8,
    /// The storage's discriminant byte, and word storage's.
    pub data_at: u32,
    pub words_tag: u8,
    /// Word storage's `Vec`: its pointer, length and capacity words.
    pub ptr_at: u32,
    pub len_at: u32,
    pub cap_at: u32,
    /// Packed byte storage's discriminant and its `Vec`'s pointer, length
    /// and capacity words.
    pub bytes_tag: u8,
    pub bytes_ptr_at: u32,
    pub bytes_len_at: u32,
    pub bytes_cap_at: u32,
    /// `f32` storage's discriminant and its `Vec`'s pointer, length and
    /// capacity words.
    pub singles_tag: u8,
    pub singles_ptr_at: u32,
    pub singles_len_at: u32,
    pub singles_cap_at: u32,
    /// [`ObjArray::may_hold_refs`], a `bool` byte.
    pub refs_at: u32,
    /// Native code may take a load's view of an array in place (its
    /// storage tag, pointer and length) instead of from
    /// `coil_native_view`. A debug or rc-check runtime checks every
    /// access, so its views come from the helper.
    pub inline_view: bool,
    /// Pushes may be written in place. A debug or rc-check runtime checks
    /// every write ([`GcData::as_mut`]), so its pushes take the helper.
    pub inline_push: bool,
}

/// Where native code reads a string's cached hash in place
/// (`docs/internals/native.md`, "Map table ops"): byte offsets from the
/// object's address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StringSlots {
    /// The header's kind byte and a string's kind.
    pub kind_at: u32,
    pub kind: u8,
    /// [`ObjString`]'s hash word: `hash_set | hash` once computed, `0`
    /// before.
    pub hash_at: u32,
    pub hash_set: u64,
    /// The bytes, for `s.len()` and `s[i]` read in place instead of from
    /// `coil_native_len` / `coil_native_str_view`: the content's
    /// discriminant byte, and per variant where its pointer and length sit.
    /// An inline string's length is a byte and its bytes follow in the
    /// object; an owned one's pointer and length are words; a shared one
    /// is `buf + shared_bytes_at + start`, its length a `u32`.
    pub data_tag_at: u32,
    pub inline_tag: u8,
    pub inline_len_at: u32,
    pub inline_bytes_at: u32,
    pub owned_tag: u8,
    pub owned_ptr_at: u32,
    pub owned_len_at: u32,
    pub shared_tag: u8,
    pub shared_buf_at: u32,
    pub shared_start_at: u32,
    pub shared_len_at: u32,
    pub shared_bytes_at: u32,
    /// Native code may read the bytes in place. A debug or rc-check
    /// runtime checks every access, so its reads take the helpers.
    pub inline_view: bool,
}

/// The [`StringSlots`] of this build.
#[must_use]
pub fn string_slots() -> StringSlots {
    static SLOTS: std::sync::OnceLock<StringSlots> = std::sync::OnceLock::new();
    if let Some(slots) = SLOTS.get() {
        return *slots;
    }
    // Obtain the checked byte-vector offsets before entering the string
    // initializer. No allocator or strategy callback runs inside it.
    let bytes = byte_array_layout();
    *SLOTS.get_or_init(|| {
        let header = GcHeader::new();
        let kind_at = (header.kind.as_ptr() as usize - std::ptr::from_ref(&header) as usize) as u32;
        let d = (std::mem::offset_of!(GcData<ObjString>, data) + std::mem::offset_of!(ObjString, data)) as u32;
        let v = super::strbuf::view_layout(bytes.words);
        StringSlots {
            kind_at,
            kind: KIND_STRING,
            hash_at: STRING_HASH_OFFSET,
            hash_set: HASH_SET,
            data_tag_at: d,
            inline_tag: v.inline_tag,
            inline_len_at: d + v.inline_len_at as u32,
            inline_bytes_at: d + v.inline_bytes_at as u32,
            owned_tag: v.owned_tag,
            owned_ptr_at: d + v.owned_ptr_at as u32,
            owned_len_at: d + v.owned_len_at as u32,
            shared_tag: v.shared_tag,
            shared_buf_at: d + v.shared_buf_at as u32,
            shared_start_at: d + v.shared_start_at as u32,
            shared_len_at: d + v.shared_len_at as u32,
            shared_bytes_at: v.shared_bytes_at as u32,
            inline_view: !cfg!(any(debug_assertions, feature = "rc-check")),
        }
    })
}

/// [`StringSlots::hash_at`], as a constant.
pub const STRING_HASH_OFFSET: u32 = (std::mem::offset_of!(GcData<ObjString>, data) + std::mem::offset_of!(ObjString, hash)) as u32;

/// [`StringSlots::hash_set`]'s bit.
pub const STRING_HASH_SET_BIT: u32 = HASH_SET.trailing_zeros();

/// Where a `Vec`'s pointer, length and capacity words sit, as offsets from
/// `base`, probed from `v` (its length differs from its capacity).
fn vec_slots<T>(base: *const u8, v: &RawBuf<T>) -> [u32; 3] {
    // SAFETY: a `Vec` is three words, its capacity, pointer and length in
    // some order.
    let words: [usize; 3] = unsafe { std::mem::transmute_copy(v) };
    let find = |w: usize| words.iter().position(|&x| x == w).expect("a Vec word") as u32;
    let (ptr, len, cap) = (find(v.as_ptr() as usize), find(v.len()), find(v.capacity()));
    assert!(v.len() != v.capacity() && ptr != len && ptr != cap);
    let at = std::ptr::from_ref(v) as usize - base as usize;
    [ptr, len, cap].map(|i| at as u32 + i * std::mem::size_of::<usize>() as u32)
}

/// The byte array and OwnedText contain exactly the same RawBuf<u8>.
/// Keep the vector-relative offsets, independent of the containing tag.
#[derive(Clone, Copy)]
struct ByteArrayLayout {
    tag: u8,
    field: u32,
    words: [u32; 3],
}

fn byte_array_layout() -> ByteArrayLayout {
    static LAYOUT: std::sync::OnceLock<ByteArrayLayout> = std::sync::OnceLock::new();
    if let Some(layout) = LAYOUT.get() {
        return *layout;
    }
    // Publish only the facts. Do not hold an initializer lock across the
    // existing real array probe, which can call a bound byte allocator.
    let mut bytes = Vec::with_capacity(5);
    bytes.push(1u8);
    let b = ObjArray::from_bytes(bytes);
    let ArrayData::Bytes(bv) = &b.data else { unreachable!("an array from bytes holds bytes") };
    let base = std::ptr::from_ref(bv).cast::<u8>();
    let layout = ByteArrayLayout {
        // SAFETY: ArrayData is repr(u8), with the tag at byte zero.
        tag: unsafe { *std::ptr::from_ref(&b.data).cast::<u8>() },
        field: (base as usize - std::ptr::from_ref(&b) as usize) as u32,
        words: vec_slots(base, bv),
    };
    #[cfg(feature = "string-audit")]
    // SAFETY: bv holds a nonempty byte allocation from ByteAllocator.
    unsafe { rawbuf::audit_string(bv.as_ptr(), "array-probe") };
    *LAYOUT.get_or_init(|| layout)
}

/// The [`ArraySlots`] of this build.
#[must_use]
pub fn array_slots() -> ArraySlots {
    let data = std::mem::offset_of!(GcData<ObjArray>, data) as u32;
    let header = GcHeader::new();
    let at = |base: *const u8, field: *const u8| (field as usize - base as usize) as u32;
    // SAFETY: `repr(u8)`: the discriminant is the first byte.
    let tag_of = |a: &ObjArray| unsafe { *std::ptr::from_ref(&a.data).cast::<u8>() };
    let mut a = ObjArray::new(Vec::with_capacity(5));
    a.push(Value::from(1_i64));
    let base = std::ptr::from_ref(&a).cast::<u8>();
    let ArrayData::Words(v) = &a.data else { unreachable!("a new array holds words") };
    let [ptr_at, len_at, cap_at] = vec_slots(base, v).map(|o| data + o);
    let bytes = byte_array_layout();
    let [bytes_ptr_at, bytes_len_at, bytes_cap_at] = bytes.words.map(|o| data + bytes.field + o);
    let mut singles = Vec::with_capacity(5);
    singles.push(1.0f32);
    let s = ObjArray::from_singles(singles);
    let ArrayData::Singles(sv) = &s.data else { unreachable!("an array from singles holds singles") };
    let [singles_ptr_at, singles_len_at, singles_cap_at] = vec_slots(std::ptr::from_ref(&s).cast(), sv).map(|o| data + o);
    ArraySlots {
        kind_at: at(std::ptr::from_ref(&header).cast(), header.kind.as_ptr()),
        kind: KIND_ARRAY,
        data_at: data + at(base, std::ptr::from_ref(&a.data).cast()),
        words_tag: tag_of(&a),
        ptr_at,
        len_at,
        cap_at,
        bytes_tag: bytes.tag,
        bytes_ptr_at,
        bytes_len_at,
        bytes_cap_at,
        singles_tag: tag_of(&s),
        singles_ptr_at,
        singles_len_at,
        singles_cap_at,
        refs_at: data + at(base, std::ptr::from_ref(&a.may_hold_refs).cast()),
        inline_push: !cfg!(any(debug_assertions, feature = "rc-check")),
        inline_view: !cfg!(any(debug_assertions, feature = "rc-check")),
    }
}

impl ObjArray {
    /// Conservative: any element may be a reference.
    pub fn new(elements: Vec<Value>) -> Self {
        Self::from_raw_words(rawbuf::from_vec(elements))
    }

    pub(crate) fn from_raw_words(elements: RawBuf<Value>) -> Self {
        let may_hold_refs = !elements.is_empty();
        Self {
            accounted: elements.capacity() * mem::size_of::<Value>(),
            data: ArrayData::Words(elements),
            may_hold_refs,
            elem_kind: common::WORD_UNKNOWN,
            stride: 1,
            tag_mask: 0,
        }
    }

    /// Classify `elements` against `heap` up front.
    pub fn from_values(elements: Vec<Value>, heap: &Heap) -> Self {
        let may_hold_refs = elements.iter().any(|v| heap.may_be_ref(*v));
        Self {
            accounted: elements.capacity() * mem::size_of::<Value>(),
            data: ArrayData::Words(rawbuf::from_vec(elements)),
            may_hold_refs,
            elem_kind: common::WORD_UNKNOWN,
            stride: 1,
            tag_mask: 0,
        }
    }

    /// `self` stamped with element kind `kind` ([`Self::set_elem_kind`]),
    /// for arrays the runtime makes of words it knows.
    pub fn of_kind(mut self, kind: u8) -> Self {
        self.set_elem_kind(kind);
        self
    }

    pub fn with_capacity(n: usize) -> Self {
        Self {
            accounted: n * mem::size_of::<Value>(),
            data: ArrayData::Words(rawbuf::with_capacity(n)),
            may_hold_refs: false,
            elem_kind: common::WORD_UNKNOWN,
            stride: 1,
            tag_mask: 0,
        }
    }

    /// A packed byte array (one byte per element).
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            accounted: bytes.capacity(),
            data: ArrayData::Bytes(rawbuf::from_vec(bytes)),
            may_hold_refs: false,
            elem_kind: common::WORD_UNKNOWN,
            stride: 1,
            tag_mask: 0,
        }
    }

    /// An array of `f32` elements, each read as the double it widens to.
    pub fn from_singles(singles: Vec<f32>) -> Self {
        Self {
            accounted: singles.capacity() * mem::size_of::<f32>(),
            data: ArrayData::Singles(rawbuf::from_vec(singles)),
            may_hold_refs: false,
            elem_kind: common::WORD_SCALAR,
            stride: 1,
            tag_mask: 0,
        }
    }

    /// An empty array of `k`-word elements with room for `n`, whose
    /// lane 0 is a reference under the tags in `tag_mask`.
    pub fn with_lanes(k: usize, n: usize, tag_mask: u64) -> Self {
        assert!(k >= 2, "a lane array has two or more words per element");
        Self {
            accounted: n * k * mem::size_of::<Value>(),
            data: ArrayData::Lanes { words: rawbuf::with_capacity(n * k) },
            may_hold_refs: tag_mask != 0,
            elem_kind: common::WORD_UNKNOWN,
            stride: Self::stride_of(k),
            tag_mask,
        }
    }

    /// A lane array of the elements laid out in `words` (`k` each).
    pub fn from_lanes(words: Vec<Value>, k: usize, tag_mask: u64) -> Self {
        assert!(k >= 2 && words.len().is_multiple_of(k), "lane words are whole elements");
        Self {
            accounted: words.capacity() * mem::size_of::<Value>(),
            may_hold_refs: tag_mask != 0 && !words.is_empty(),
            data: ArrayData::Lanes { words: rawbuf::from_vec(words) },
            elem_kind: common::WORD_UNKNOWN,
            stride: Self::stride_of(k),
            tag_mask,
        }
    }

    /// A lane array's `k` as [`Self::stride`].
    fn stride_of(k: usize) -> u8 {
        u8::try_from(k).expect("a lane array has at most 255 words per element")
    }

    /// Turn a lane array into one word per element in place: `boxes` holds
    /// each element's object, in order. The array stays the same object;
    /// its element kind is pointer, as a boxed two-word element's
    /// (`array_elem_stamp`).
    pub fn lanes_into_words(&mut self, boxes: Vec<Value>) {
        debug_assert_eq!(boxes.len(), self.len(), "a box per element");
        self.may_hold_refs = !boxes.is_empty();
        self.data = ArrayData::Words(rawbuf::from_vec(boxes));
        self.stride = 1;
        self.elem_kind = common::WORD_POINTER;
        self.tag_mask = 0;
    }

    /// Words per element: `1` but for a lane array.
    #[inline]
    pub fn lanes(&self) -> usize {
        match &self.data {
            ArrayData::Lanes { .. } => usize::from(self.stride),
            _ => 1,
        }
    }

    /// A lane array's pointer tags ([`Self::with_lanes`]).
    #[inline]
    pub fn tag_mask(&self) -> u64 {
        self.tag_mask
    }

    /// A lane array's words, `k` per element.
    #[inline]
    pub fn lane_words(&self) -> Option<&[Value]> {
        match &self.data {
            ArrayData::Lanes { words, .. } => Some(words),
            _ => None,
        }
    }

    /// Element `i`'s words in a lane array.
    #[inline]
    pub fn get_lanes(&self, i: usize) -> Option<&[Value]> {
        let k = &usize::from(self.stride);
        match &self.data {
            ArrayData::Lanes { words } => words.get(i * k..(i + 1) * k),
            _ => None,
        }
    }

    /// Overwrite element `i` of a lane array (`false` out of range).
    #[inline]
    pub fn set_lanes(&mut self, i: usize, lanes: &[Value]) -> bool {
        let k = &usize::from(self.stride);
        let mask = self.tag_mask;
        let ArrayData::Lanes { words } = &mut self.data else {
            panic!("set_lanes on an array of one-word elements");
        };
        let Some(slot) = words.get_mut(i * *k..(i + 1) * *k) else {
            return false;
        };
        slot.copy_from_slice(lanes);
        if mask != 0 {
            self.note();
        }
        true
    }

    /// Append one element to a lane array.
    #[inline]
    pub fn push_lanes(&mut self, lanes: &[Value]) {
        let k = &usize::from(self.stride);
        let mask = self.tag_mask;
        let ArrayData::Lanes { words } = &mut self.data else {
            panic!("push_lanes on an array of one-word elements");
        };
        debug_assert_eq!(lanes.len(), *k);
        reserve_elements(words, lanes.len());
        words.extend_from_slice(lanes);
        if mask != 0 {
            self.note();
        }
    }

    /// Remove the last element of a lane array into `out`.
    #[inline]
    pub fn pop_lanes(&mut self, out: &mut [Value]) -> bool {
        let k = &usize::from(self.stride);
        let ArrayData::Lanes { words } = &mut self.data else {
            panic!("pop_lanes on an array of one-word elements");
        };
        if words.len() < *k {
            return false;
        }
        let at = words.len() - *k;
        out.copy_from_slice(&words[at..]);
        words.truncate(at);
        true
    }

    /// Insert one element at `i` of a lane array (caller checks `i <= len`).
    pub fn insert_lanes(&mut self, i: usize, lanes: &[Value]) {
        let k = &usize::from(self.stride);
        let mask = self.tag_mask;
        let ArrayData::Lanes { words } = &mut self.data else {
            panic!("insert_lanes on an array of one-word elements");
        };
        let at = i * *k;
        reserve_elements(words, lanes.len());
        words.splice(at..at, lanes.iter().copied());
        if mask != 0 {
            self.note();
        }
    }

    /// Remove element `i` of a lane array into `out` (caller checks `i < len`).
    pub fn remove_lanes(&mut self, i: usize, out: &mut [Value]) {
        let k = &usize::from(self.stride);
        let ArrayData::Lanes { words } = &mut self.data else {
            panic!("remove_lanes on an array of one-word elements");
        };
        let at = i * *k;
        out.copy_from_slice(&words[at..at + *k]);
        words.drain(at..at + *k);
    }

    /// Each stored word with the kind the collector reads it as: an
    /// array's element kind, or a lane array's per lane (lane 0 a pointer
    /// or a scalar by the element's tag, the rest scalars).
    pub(crate) fn kinded_words(&self) -> impl Iterator<Item = (Value, u8)> + '_ {
        let k = &usize::from(self.stride);
        let (words, k, kind): (&[Value], usize, u8) = match &self.data {
            ArrayData::Words(w) => (w, 1, self.elem_kind),
            ArrayData::Bytes(_) | ArrayData::Singles(_) => (&[], 1, common::WORD_SCALAR),
            ArrayData::Lanes { words } => (words, *k, common::WORD_SCALAR),
        };
        let mask = self.tag_mask;
        words.iter().enumerate().map(move |(i, &v)| {
            if k == 1 {
                return (v, kind);
            }
            (v, if Self::lane_pointer(words, k, mask, i) { common::WORD_POINTER } else { common::WORD_SCALAR })
        })
    }

    /// Whether word `i` of lane words `words` (`k` per element) is a
    /// reference: of a two-word element, lane 0 of an element whose tag
    /// (lane 1) is in `mask`; of a wide element (`k` > 2), lane `j` when
    /// bit `j` of `mask` is set (a heap leaf of its tuple).
    #[inline]
    pub(crate) fn lane_pointer(words: &[Value], k: usize, mask: u64, i: usize) -> bool {
        let lane = i % k;
        if k > 2 {
            return mask >> lane & 1 == 1;
        }
        lane == 0 && words.get(i + 1).is_some_and(|t| t.bits() < 64 && mask >> t.bits() & 1 == 1)
    }

    /// Element word kind (`common::WORD_*`).
    #[inline]
    pub fn elem_kind(&self) -> u8 {
        self.elem_kind
    }

    /// The element kind a walk reads the words by: a pointer or scalar
    /// stamp, else unknown. A scalar stamp names no object: its words are
    /// not walked (a wrong one could only keep objects alive, never free
    /// one early).
    #[inline]
    pub fn gc_elem_kind(&self) -> u8 {
        match self.elem_kind {
            common::WORD_POINTER | common::WORD_SCALAR => self.elem_kind,
            _ => common::WORD_UNKNOWN,
        }
    }

    /// Whether no element word names an object by the array's stamp or
    /// storage: nothing written that may, bytes, or one-word elements
    /// stamped scalar.
    #[inline]
    pub fn holds_no_refs(&self) -> bool {
        !self.may_hold_refs || matches!(self.data, ArrayData::Bytes(_) | ArrayData::Singles(_)) || (self.lanes() == 1 && self.elem_kind == common::WORD_SCALAR)
    }

    /// Stamp the static element kind. A pointer or scalar kind is kept
    /// (the collector reads a scalar one as unknown, [`Self::gc_elem_kind`]);
    /// a byte kind packs the elements when they all fit.
    #[inline]
    pub fn set_elem_kind(&mut self, kind: u8) {
        if kind == common::WORD_POINTER || kind == common::WORD_SCALAR {
            self.elem_kind = kind;
        } else if kind == common::WORD_BYTE {
            self.pack();
        } else if kind == common::WORD_F32 {
            self.elem_kind = common::WORD_SCALAR;
            self.pack_singles();
        }
    }

    /// True when elements are stored one `f32` each.
    #[inline]
    pub fn is_singles(&self) -> bool {
        matches!(self.data, ArrayData::Singles(_))
    }

    /// Switch to `f32` storage when every element is exactly an `f32`;
    /// otherwise no-op.
    pub fn pack_singles(&mut self) {
        let ArrayData::Words(words) = &self.data else {
            return;
        };
        let mut singles = rawbuf::with_capacity(words.capacity());
        for v in words {
            match single_of(*v) {
                Some(s) => singles.push(s),
                None => return,
            }
        }
        self.data = ArrayData::Singles(singles);
        self.may_hold_refs = false;
    }

    /// The elements as `f32`s, when stored so.
    #[inline]
    pub fn singles(&self) -> Option<&[f32]> {
        match &self.data {
            ArrayData::Singles(s) => Some(s),
            _ => None,
        }
    }

    /// `f32` storage for in-place writes of singles (no unpack, no new
    /// references).
    #[inline]
    pub fn singles_mut(&mut self) -> Option<&mut RawBuf<f32>> {
        match &mut self.data {
            ArrayData::Singles(s) => Some(s),
            _ => None,
        }
    }

    /// Positive proof of a fixed-width scalar word layout. A negative
    /// reference hint alone would also admit empty or untyped storage.
    #[inline]
    pub(crate) fn is_scalar_words(&self) -> bool {
        matches!(self.data, ArrayData::Words(_))
            && self.stride == 1
            && self.tag_mask == 0
            && self.elem_kind == common::WORD_SCALAR
    }

    /// True when elements are stored one byte each.
    #[inline]
    pub fn is_packed(&self) -> bool {
        matches!(self.data, ArrayData::Bytes(_))
    }

    /// Switch to byte storage when every element fits; otherwise no-op.
    pub fn pack(&mut self) {
        let ArrayData::Words(words) = &self.data else {
            return;
        };
        let mut bytes = rawbuf::with_capacity(words.capacity());
        for v in words {
            match byte_of(*v) {
                Some(b) => bytes.push(b),
                None => return,
            }
        }
        self.data = ArrayData::Bytes(bytes);
        self.may_hold_refs = false;
    }

    /// Switch to word storage (a store that does not fit in a byte).
    #[cold]
    #[inline(never)]
    fn unpack(&mut self) {
        match &self.data {
            ArrayData::Bytes(bytes) => {
                let mut words = rawbuf::with_capacity(bytes.capacity());
                words.extend(bytes.iter().map(|b| word_of(*b)));
                self.data = ArrayData::Words(words);
            }
            ArrayData::Singles(singles) => {
                let mut words = rawbuf::with_capacity(singles.capacity());
                words.extend(singles.iter().map(|s| word_of_single(*s)));
                self.data = ArrayData::Words(words);
            }
            ArrayData::Words(_) | ArrayData::Lanes { .. } => {}
        }
    }

    /// Word storage, unpacking first when needed.
    #[inline]
    fn words_vec(&mut self) -> &mut RawBuf<Value> {
        if let ArrayData::Bytes(_) | ArrayData::Singles(_) = self.data {
            self.unpack();
        }
        match &mut self.data {
            ArrayData::Words(w) => w,
            ArrayData::Bytes(_) | ArrayData::Singles(_) => unreachable!(),
            ArrayData::Lanes { .. } => lane_misuse(),
        }
    }

    /// The elements as words, when not packed.
    #[inline]
    pub fn words(&self) -> Option<&[Value]> {
        match &self.data {
            ArrayData::Words(w) => Some(w),
            ArrayData::Bytes(_) | ArrayData::Singles(_) | ArrayData::Lanes { .. } => None,
        }
    }

    /// The elements as bytes, when packed.
    #[inline]
    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.data {
            ArrayData::Words(..) | ArrayData::Singles(_) | ArrayData::Lanes { .. } => None,
            ArrayData::Bytes(b) => Some(b),
        }
    }

    /// Packed bytes for in-place byte writes (no unpack, no new references).
    #[inline]
    pub fn bytes_mut(&mut self) -> Option<&mut RawBuf<u8>> {
        match &mut self.data {
            ArrayData::Words(..) | ArrayData::Singles(_) | ArrayData::Lanes { .. } => None,
            ArrayData::Bytes(b) => Some(b),
        }
    }

    /// Iterate the elements as words.
    #[inline]
    pub fn iter(&self) -> ArrayIter<'_> {
        match &self.data {
            ArrayData::Words(w) => ArrayIter::Words(w.iter().copied()),
            ArrayData::Bytes(b) => ArrayIter::Bytes(b.iter()),
            ArrayData::Singles(s) => ArrayIter::Singles(s.iter()),
            ArrayData::Lanes { .. } => lane_misuse(),
        }
    }

    /// A fresh array with a copy of these elements in the same storage and
    /// with the same element kind (the same words, so a pointer kind still
    /// holds).
    pub fn copy(&self) -> Self {
        let data = match &self.data {
            ArrayData::Words(w) => ArrayData::Words(w.clone()),
            ArrayData::Bytes(b) => ArrayData::Bytes(b.clone()),
            ArrayData::Singles(s) => ArrayData::Singles(s.clone()),
            ArrayData::Lanes { words } => ArrayData::Lanes { words: words.clone() },
        };
        let mut copy = Self {
            data, may_hold_refs: self.may_hold_refs, elem_kind: self.elem_kind,
            stride: self.stride, tag_mask: self.tag_mask, accounted: 0,
        };
        copy.accounted = copy.storage_bytes();
        copy
    }

    /// Copy of the elements as words.
    pub fn to_vec(&self) -> Vec<Value> {
        match &self.data {
            ArrayData::Words(w) => w.to_vec(),
            ArrayData::Bytes(b) => b.iter().map(|b| word_of(*b)).collect(),
            ArrayData::Singles(s) => s.iter().map(|s| word_of_single(*s)).collect(),
            ArrayData::Lanes { .. } => lane_misuse(),
        }
    }

    /// Copy of elements `start..end` as words (caller checks bounds).
    pub fn slice_to_vec(&self, start: usize, end: usize) -> Vec<Value> {
        match &self.data {
            ArrayData::Words(w) => w[start..end].to_vec(),
            ArrayData::Bytes(b) => b[start..end].iter().map(|b| word_of(*b)).collect(),
            ArrayData::Singles(s) => s[start..end].iter().map(|s| word_of_single(*s)).collect(),
            ArrayData::Lanes { .. } => lane_misuse(),
        }
    }

    /// Element `i` as a word.
    #[inline]
    pub fn get(&self, i: usize) -> Option<Value> {
        match &self.data {
            ArrayData::Words(w) => w.get(i).copied(),
            ArrayData::Bytes(b) => b.get(i).map(|b| word_of(*b)),
            ArrayData::Singles(s) => s.get(i).map(|s| word_of_single(*s)),
            ArrayData::Lanes { .. } => lane_misuse(),
        }
    }

    /// `elements[index]` with the runtime's bounds rules: `unchecked` is a proven
    /// index; otherwise out of range returns `None`.
    #[inline(always)]
    pub fn read_indexed(&self, index: i64, unchecked: bool) -> Option<Value> {
        match &self.data {
            ArrayData::Words(w) => read_indexed_in(w, index, unchecked),
            ArrayData::Bytes(b) => read_indexed_in(b, index, unchecked).map(word_of),
            ArrayData::Singles(s) => read_indexed_in(s, index, unchecked).map(word_of_single),
            ArrayData::Lanes { .. } => lane_misuse(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.data {
            ArrayData::Words(w) => w.len(),
            ArrayData::Bytes(b) => b.len(),
            ArrayData::Singles(s) => s.len(),
            ArrayData::Lanes { words } => words.len() / usize::from(self.stride),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Element capacity.
    #[inline]
    pub fn capacity(&self) -> usize {
        match &self.data {
            ArrayData::Words(w) => w.capacity(),
            ArrayData::Bytes(b) => b.capacity(),
            ArrayData::Singles(s) => s.capacity(),
            ArrayData::Lanes { words } => words.capacity() / usize::from(self.stride),
        }
    }

    /// Bytes of element storage (capacity × element width), for heap
    /// accounting.
    #[inline]
    pub fn storage_bytes(&self) -> usize {
        match &self.data {
            ArrayData::Words(w) => w.capacity() * mem::size_of::<Value>(),
            ArrayData::Lanes { words: w, .. } => w.capacity() * mem::size_of::<Value>(),
            ArrayData::Bytes(b) => b.capacity(),
            ArrayData::Singles(s) => s.capacity() * mem::size_of::<f32>(),
        }
    }

    /// Bring the counted storage size up to date: `(old, new)` for
    /// [`Heap::account_resize`] when it changed (a grow, a pack, an unpack).
    #[inline]
    pub fn take_resize(&mut self) -> Option<(usize, usize)> {
        let now = self.storage_bytes();
        if now == self.accounted {
            return None;
        }
        Some((mem::replace(&mut self.accounted, now), now))
    }

    /// False when no element can be a heap reference (marking skips them).
    #[inline]
    pub fn may_hold_refs(&self) -> bool {
        self.may_hold_refs
    }

    /// The element words in place, for native code (`None` for a byte
    /// array). `for_store` marks the array as a runtime store would.
    /// [`Self::words_view`] for loads only: no write to the object, so a
    /// thread may view an array it shares with others.
    /// A byte array's packed bytes in place, for native code (`None` for
    /// any other storage). Native code stores only bytes through it.
    pub(crate) fn bytes_view(&self) -> Option<(*mut u8, usize)> {
        match &self.data {
            ArrayData::Bytes(b) => Some((b.as_ptr().cast_mut(), b.len())),
            ArrayData::Words(_) | ArrayData::Singles(_) | ArrayData::Lanes { .. } => None,
        }
    }

    /// An `f32` array's singles in place, for native code (`None` for any
    /// other storage). Native code stores only singles through it.
    pub(crate) fn singles_view(&self) -> Option<(*mut f32, usize)> {
        match &self.data {
            ArrayData::Singles(s) => Some((s.as_ptr().cast_mut(), s.len())),
            _ => None,
        }
    }

    pub(crate) fn words_view_for_load(&self) -> Option<(*mut Value, usize)> {
        match &self.data {
            ArrayData::Words(w) => Some((w.as_ptr().cast_mut(), w.len())),
            ArrayData::Bytes(_) | ArrayData::Singles(_) | ArrayData::Lanes { .. } => None,
        }
    }

    /// The words in place for native code's stores, marked as a runtime
    /// store would.
    #[inline]
    pub(crate) fn words_view_for_store(&mut self) -> Option<(*mut Value, usize)> {
        self.note();
        match &mut self.data {
            ArrayData::Words(w) => Some((w.as_mut_ptr(), w.len())),
            ArrayData::Bytes(_) | ArrayData::Singles(_) | ArrayData::Lanes { .. } => None,
        }
    }

    /// A lane array's words in place when it has `k` words per element,
    /// for native code, with its element count (`None` for any other
    /// array). Loads only: no write to the object
    /// ([`Self::words_view_for_load`]).
    pub(crate) fn lanes_view_for_load(&self, k: usize) -> Option<(*mut Value, usize)> {
        match &self.data {
            ArrayData::Lanes { words } if usize::from(self.stride) == k => Some((words.as_ptr().cast_mut(), words.len() / k)),
            _ => None,
        }
    }

    /// [`Self::lanes_view_for_load`] for stores: marks the array as
    /// [`Self::set_lanes`] does when an element may hold a reference.
    pub(crate) fn lanes_view(&mut self, k: usize) -> Option<(*mut Value, usize)> {
        if self.tag_mask != 0 {
            self.note();
        }
        self.lanes_view_for_load(k)
    }

    /// A write may add a reference: the next mark rescans.
    #[inline(always)]
    fn note(&mut self) {
        // Test first: rewriting the byte on every store costs more than the
        // (predictable) branch in hot store loops.
        if !self.may_hold_refs {
            self.may_hold_refs = true;
        }
    }


    /// Store a numeric SIMD lane (never a reference) without classifying.
    ///
    /// # Safety
    /// `i` must be in bounds and `v` must not be a heap reference.
    #[inline(always)]
    pub unsafe fn set_numeric_unchecked(&mut self, i: usize, v: Value) {
        if let ArrayData::Bytes(b) = &mut self.data
            && let Some(byte) = byte_of(v)
        {
            unsafe { *b.get_unchecked_mut(i) = byte };
            return;
        }
        if let ArrayData::Singles(s) = &mut self.data
            && let Some(single) = single_of(v)
        {
            unsafe { *s.get_unchecked_mut(i) = single };
            return;
        }
        unsafe { *self.words_vec().get_unchecked_mut(i) = v };
    }

    #[inline(always)]
    pub fn push(&mut self, v: Value) {
        if let ArrayData::Words(w) = &mut self.data {
            if !self.may_hold_refs {
                self.may_hold_refs = true;
            }
            push_element(w, v, true);
        } else {
            self.push_packed(v);
        }
    }

    /// [`Self::push`] onto byte storage.
    #[inline(never)]
    fn push_packed(&mut self, v: Value) {
        if let ArrayData::Bytes(b) = &mut self.data
            && let Some(byte) = byte_of(v)
        {
            push_element(b, byte, false);
            return;
        }
        if let ArrayData::Singles(s) = &mut self.data
            && let Some(single) = single_of(v)
        {
            push_element(s, single, false);
            return;
        }
        self.note();
        let words = self.words_vec();
        push_element(words, v, false);
    }

    /// How many words the elements take: one per element, `k` per element
    /// of a lane array, none for packed bytes ([`Self::word_at`]).
    pub(crate) fn word_count(&self) -> usize {
        match &self.data {
            ArrayData::Words(w) => w.len(),
            ArrayData::Bytes(_) | ArrayData::Singles(_) => 0,
            ArrayData::Lanes { words } => words.len(),
        }
    }

    /// Word `i` of the elements' storage, lanes included ([`Self::word_count`]).
    pub(crate) fn word_at(&self, i: usize) -> Option<Value> {
        match &self.data {
            ArrayData::Words(w) => w.get(i).copied(),
            ArrayData::Bytes(_) | ArrayData::Singles(_) => None,
            ArrayData::Lanes { words } => words.get(i).copied(),
        }
    }

    /// Overwrite word `i` of the elements' storage ([`Self::word_at`]).
    pub(crate) fn set_word_at(&mut self, i: usize, v: Value) {
        if i >= self.word_count() {
            return;
        }
        if matches!(self.data, ArrayData::Words(..)) {
            self.set(i, v);
        } else if let ArrayData::Lanes { words } = &mut self.data {
            words[i] = v;
            self.note();
        }
    }

    /// Overwrite element `i` (caller checks bounds).
    #[inline]
    pub fn set(&mut self, i: usize, v: Value) {
        match &mut self.data {
            ArrayData::Words(w) => {
                if !self.may_hold_refs {
                    self.may_hold_refs = true;
                }
                w[i] = v;
            }
            ArrayData::Bytes(b) if let Some(byte) = byte_of(v) => b[i] = byte,
            ArrayData::Singles(s) if let Some(single) = single_of(v) => s[i] = single,
            _ => {
                self.note();
                self.words_vec()[i] = v;
            }
        }
    }

    /// Unchecked [`Self::set`]; `i < len` is the caller's proof.
    ///
    /// # Safety
    /// `i` must be in bounds.
    #[inline]
    pub unsafe fn set_unchecked(&mut self, i: usize, v: Value) {
        match &mut self.data {
            ArrayData::Words(w) => {
                if !self.may_hold_refs {
                    self.may_hold_refs = true;
                }
                unsafe { *w.get_unchecked_mut(i) = v };
            }
            ArrayData::Bytes(b) if let Some(byte) = byte_of(v) => unsafe { *b.get_unchecked_mut(i) = byte },
            ArrayData::Singles(s) if let Some(single) = single_of(v) => unsafe { *s.get_unchecked_mut(i) = single },
            _ => {
                self.note();
                unsafe { *self.words_vec().get_unchecked_mut(i) = v };
            }
        }
    }

    /// `elements[index] = value` with the runtime's bounds rules: `unchecked` is a
    /// proven index; otherwise out of range returns `false`.
    #[inline(always)]
    pub fn store_indexed(&mut self, index: i64, value: Value, unchecked: bool) -> bool {
        let len = self.len();
        let idx = index as usize;
        if unchecked {
            promise!(index >= 0);
            promise!(idx < len);
        } else if index < 0 || idx >= len {
            return false;
        }
        match &mut self.data {
            ArrayData::Words(elements) => {
                unsafe {
                    *elements.get_unchecked_mut(idx) = value;
                }
                if !self.may_hold_refs {
                    self.may_hold_refs = true;
                }
            }
            ArrayData::Bytes(b) => match byte_of(value) {
                Some(byte) => unsafe { *b.get_unchecked_mut(idx) = byte },
                None => {
                    self.note();
                    unsafe { *self.words_vec().get_unchecked_mut(idx) = value };
                }
            },
            ArrayData::Singles(s) => match single_of(value) {
                Some(single) => unsafe { *s.get_unchecked_mut(idx) = single },
                None => {
                    self.note();
                    unsafe { *self.words_vec().get_unchecked_mut(idx) = value };
                }
            },
            ArrayData::Lanes { .. } => lane_misuse(),
        }
        true
    }

    /// Remove and return the last element.
    #[inline]
    pub fn pop(&mut self) -> Option<Value> {
        match &mut self.data {
            ArrayData::Words(w) => w.pop(),
            ArrayData::Bytes(b) => b.pop().map(word_of),
            ArrayData::Singles(s) => s.pop().map(word_of_single),
            ArrayData::Lanes { .. } => lane_misuse(),
        }
    }

    /// Insert `v` at `i` (caller checks `i <= len`).
    pub fn insert(&mut self, i: usize, v: Value) {
        if let ArrayData::Bytes(b) = &mut self.data
            && let Some(byte) = byte_of(v)
        {
            reserve_elements(b, 1);
            b.insert(i, byte);
            return;
        }
        if let ArrayData::Singles(s) = &mut self.data
            && let Some(single) = single_of(v)
        {
            reserve_elements(s, 1);
            s.insert(i, single);
            return;
        }
        self.note();
        let words = self.words_vec();
        reserve_elements(words, 1);
        words.insert(i, v);
    }

    /// Remove element `i` (caller checks `i < len`).
    pub fn remove(&mut self, i: usize) -> Value {
        match &mut self.data {
            ArrayData::Words(w) => w.remove(i),
            ArrayData::Bytes(b) => word_of(b.remove(i)),
            ArrayData::Singles(s) => word_of_single(s.remove(i)),
            ArrayData::Lanes { .. } => lane_misuse(),
        }
    }

    /// Drop elements `from..to`, the ones after them moving down (the
    /// range cut to the length).
    pub fn drain_range(&mut self, from: usize, to: usize) {
        let k = &usize::from(self.stride);
        let to = to.min(self.len());
        let from = from.min(to);
        match &mut self.data {
            ArrayData::Words(w) => drop(w.drain(from..to)),
            ArrayData::Bytes(b) => drop(b.drain(from..to)),
            ArrayData::Singles(s) => drop(s.drain(from..to)),
            ArrayData::Lanes { words } => drop(words.drain(from * *k..to * *k)),
        }
    }

    /// Move the last element to `i`, elements `i..` moving up one (nothing
    /// when `i` is not below the length).
    pub fn rotate_last_to(&mut self, i: usize) {
        let k = &usize::from(self.stride);
        if i >= self.len() {
            return;
        }
        match &mut self.data {
            ArrayData::Words(w) => w[i..].rotate_right(1),
            ArrayData::Bytes(b) => b[i..].rotate_right(1),
            ArrayData::Singles(s) => s[i..].rotate_right(1),
            ArrayData::Lanes { words } => words[i * *k..].rotate_right(*k),
        }
    }

    pub fn clear(&mut self) {
        match &mut self.data {
            ArrayData::Words(w) | ArrayData::Lanes { words: w, .. } => w.clear(),
            ArrayData::Bytes(b) => b.clear(),
            ArrayData::Singles(s) => s.clear(),
        }
    }

    /// Append elements `lo..hi` of `src` (caller checks bounds; `src` is
    /// another array). Packed into packed is one copy.
    pub fn extend_from(&mut self, src: &Self, lo: usize, hi: usize) {
        self.reserve(hi - lo);
        match (&mut self.data, &src.data) {
            (ArrayData::Bytes(out), ArrayData::Bytes(inp)) => out.extend_from_slice(&inp[lo..hi]),
            (ArrayData::Singles(out), ArrayData::Singles(inp)) => out.extend_from_slice(&inp[lo..hi]),
            (ArrayData::Words(out), ArrayData::Words(inp)) => {
                out.extend_from_slice(&inp[lo..hi]);
                if src.may_hold_refs {
                    self.note();
                }
            }
            (ArrayData::Lanes { words: out }, ArrayData::Lanes { words: inp }) if self.stride == src.stride => {
                let k = &usize::from(self.stride);
                out.extend_from_slice(&inp[lo * *k..hi * *k]);
                if src.may_hold_refs {
                    self.note();
                }
            }
            (ArrayData::Lanes { .. }, _) | (_, ArrayData::Lanes { .. }) => lane_misuse(),
            _ => {
                for i in lo..hi {
                    self.push(src.get(i).expect("in bounds"));
                }
            }
        }
    }

    /// Append `bytes`, each as an `int` element.
    pub fn extend_bytes(&mut self, bytes: &[u8]) {
        if let ArrayData::Bytes(out) = &mut self.data {
            reserve_elements(out, bytes.len());
            out.extend_from_slice(bytes);
            return;
        }
        if matches!(self.data, ArrayData::Singles(_)) {
            self.note();
        }
        let out = self.words_vec();
        reserve_elements(out, bytes.len());
        out.extend(bytes.iter().map(|&b| Value::from(i64::from(b))));
    }

    /// Push `v` `n` times.
    pub fn fill_push(&mut self, v: Value, n: usize) {
        if let ArrayData::Bytes(b) = &mut self.data
            && let Some(byte) = byte_of(v)
        {
            reserve_elements(b, n);
            b.resize(b.len() + n, byte);
            return;
        }
        if let ArrayData::Singles(s) = &mut self.data
            && let Some(single) = single_of(v)
        {
            reserve_elements(s, n);
            s.resize(s.len() + n, single);
            return;
        }
        self.note();
        let w = self.words_vec();
        reserve_elements(w, n);
        w.resize(w.len() + n, v);
    }

    pub fn reserve(&mut self, extra: usize) {
        let k = &usize::from(self.stride);
        match &mut self.data {
            ArrayData::Words(w) => reserve_elements(w, extra),
            ArrayData::Bytes(b) => reserve_elements(b, extra),
            ArrayData::Singles(s) => reserve_elements(s, extra),
            ArrayData::Lanes { words } => reserve_elements(words, extra.checked_mul(*k).expect("lane capacity overflow")),
        }
    }

    /// The elements narrowed to bytes (`as u8`): one copy when packed.
    /// Packed bytes moved out, leaving the array empty
    /// ([`Self::restore_bytes`] puts them back); `None` for word storage.
    pub fn take_bytes(&mut self) -> Option<RawBuf<u8>> {
        match &mut self.data {
            ArrayData::Words(..) | ArrayData::Singles(_) | ArrayData::Lanes { .. } => None,
            ArrayData::Bytes(b) => Some(std::mem::replace(b, rawbuf::with_capacity(0))),
        }
    }

    /// Put back the bytes [`Self::take_bytes`] took.
    pub fn restore_bytes(&mut self, bytes: RawBuf<u8>) {
        self.data = ArrayData::Bytes(bytes);
    }

    pub fn to_byte_vec(&self) -> Vec<u8> {
        match &self.data {
            ArrayData::Words(w) => w.iter().map(|v| v.as_int() as u8).collect(),
            ArrayData::Bytes(b) => b.to_vec(),
            ArrayData::Singles(s) => s.iter().map(|&s| word_of_single(s).as_int() as u8).collect(),
            ArrayData::Lanes { .. } => lane_misuse(),
        }
    }

    /// Overwrite elements `at..` with `bytes` (bytes past the end are
    /// dropped): one copy when packed.
    pub fn write_bytes_at(&mut self, at: usize, bytes: &[u8]) {
        let n = bytes.len().min(self.len().saturating_sub(at));
        match &mut self.data {
            ArrayData::Bytes(b) => b[at..at + n].copy_from_slice(&bytes[..n]),
            ArrayData::Words(w) => {
                for (slot, &b) in w[at..at + n].iter_mut().zip(bytes) {
                    *slot = word_of(b);
                }
            }
            ArrayData::Singles(_) => {
                for (i, &b) in bytes[..n].iter().enumerate() {
                    self.set(at + i, word_of(b));
                }
            }
            ArrayData::Lanes { .. } => lane_misuse(),
        }
    }

    /// Overwrite elements from the start with `values` (extra values are
    /// dropped).
    pub fn overwrite_prefix(&mut self, values: impl IntoIterator<Item = Value>) {
        let len = self.len();
        for (i, v) in values.into_iter().take(len).enumerate() {
            self.set(i, v);
        }
    }

    /// Raw word access for writes the classifier does not see. Unpacks a
    /// byte array and marks the array as possibly holding references
    /// (always safe).
    #[inline(always)]
    pub fn words_mut(&mut self) -> &mut RawBuf<Value> {
        self.may_hold_refs = true;
        if let ArrayData::Bytes(_) | ArrayData::Singles(_) = self.data {
            self.unpack();
        }
        match &mut self.data {
            ArrayData::Words(w) => w,
            ArrayData::Bytes(_) | ArrayData::Singles(_) => unreachable!(),
            ArrayData::Lanes { .. } => lane_misuse(),
        }
    }

    /// Word elements for the collector's in-place fixups (compaction); no
    /// flag change, `None` for packed bytes (never references).
    #[inline]
    pub(crate) fn gc_words(&self) -> Option<&[Value]> {
        match &self.data {
            ArrayData::Words(w) | ArrayData::Lanes { words: w, .. } => Some(w),
            ArrayData::Bytes(_) | ArrayData::Singles(_) => None,
        }
    }

}

/// A one-word element read or write on a lane array: a code path that
/// does not know the array's stride. Loud, never a misread.
#[cold]
#[inline(never)]
#[track_caller]
fn lane_misuse() -> ! {
    panic!("an array of two-word elements read or written one word per element")
}

/// Shared bounds rule of [`ObjArray::read_indexed`].
#[inline(always)]
fn read_indexed_in<T: Copy>(elements: &[T], index: i64, unchecked: bool) -> Option<T> {
    let len = elements.len();
    if unchecked {
        let idx = index as usize;
        promise!(index >= 0);
        promise!(idx < len);
        Some(unsafe { *elements.get_unchecked(idx) })
    } else if index >= 0 && (index as usize) < len {
        Some(unsafe { *elements.get_unchecked(index as usize) })
    } else {
        None
    }
}

/// Suspended async function state: saved stack segment + call frames.
pub struct ObjCoroutine {
    pub state: CoroState,
    pub resume_ip: usize,
    /// Stack segment (args + locals + operands) relative to segment base 0.
    pub saved_stack: Vec<Value>,
    /// Bitmask of `saved_stack` slots that hold heap pointers (for precise GC).
    /// When zero, GC conservatively scans every slot.
    pub saved_live_mask: u64,
    /// The body has run: a close has `defer`s to run only after this.
    pub started: bool,
    /// Listed for a close by the collector: it suspended with a `defer`
    /// armed ([`Heap::note_closeable`]).
    pub closeable: bool,
    /// The suspended continuation, either a fiber or a heap-parked call.
    /// Its frame retains its counts. Resume and close take it exactly once.
    pub native: Option<Box<crate::native::GenFiber>>,
    /// While it is suspended at a yield: where its frame's homes are and
    /// which of them own a count (`NativeCtx::gen_homes`), the words its
    /// frame holds that the cycle collector sees. `(0, _)`: unknown.
    pub frame: (u64, u64),
}

/// Explicit strong GC pin: keeps `payload` alive while this object is reachable.
pub struct ObjRoot {
    /// Rooted value; `None` after [`crate::gc_handles`] unroot.
    pub payload: Option<Member>,
}

/// Non-rooting handle to a value; cleared when the referent is unmarked.
pub struct ObjWeak {
    /// Referent (immediate or heap address). Not traced by mark-sweep.
    pub target: Cell<Value>,
    /// Set when the referent dies (or after an explicit clear).
    pub cleared: Cell<bool>,
}

/// First-class function value: a monomorphic function, partial application
/// or explicit-capture lambda (`MakeFn`), or a generic function value
/// (`MakePolyFn*`, which sets [`Self::dicts`]).
pub struct ObjFn {
    /// Entry id of the body.
    pub entry: u32,
    /// Fixed arity, or rest `nfixed` when `is_rest`.
    pub arity: u32,
    /// Trailing rest parameter packs extra args into `[T]`.
    pub is_rest: bool,
    /// Bitmask of which fixed param slots are already filled (partial apply).
    pub filled_mask: u64,
    /// Values for filled param slots (decl order among filled bits).
    pub captured_args: Vec<Value>,
    /// Explicit `use (x, y)` capture snapshot (leading frame locals).
    pub captures: Vec<Value>,
    /// Generic function value: dictionary evidence captured when the value
    /// escaped a constrained scope, merged with the call site's dictionaries
    /// by `CallIndirect`. A `None` slot takes application-time evidence.
    /// `None` for a monomorphic function.
    pub dicts: Option<Vec<Option<Member>>>,
    /// Packed kinds (`common::PackedKinds`) of [`Self::captures`] then
    /// [`Self::captured_args`], as the value's construction recorded them;
    /// `0` where it recorded none.
    pub word_kinds: common::PackedKinds,
}

impl ObjFn {
    /// Generic function value at `entry` declaring `arity` parameters (0:
    /// unrecorded) with captured evidence `dicts`.
    pub fn poly(entry: u32, arity: u32, dicts: Vec<Option<Member>>) -> Self {
        Self {
            entry,
            arity,
            is_rest: false,
            filled_mask: 0,
            captured_args: Vec::new(),
            captures: Vec::new(),
            dicts: Some(dicts),
            word_kinds: 0,
        }
    }
}

/// Host-backed non-blocking IO stream (file / stdio / TCP / UDP).
pub struct ObjStream {
    pub handle: Option<crate::io_handle::NativeHandle>,
    pub kind: StreamKind,
    pub closed: bool,
    /// Soft deadline for sync read adapters / handshake reads (`None` = wait forever).
    pub read_timeout: Option<std::time::Duration>,
    /// Soft deadline for sync write adapters / handshake writes (`None` = wait forever).
    pub write_timeout: Option<std::time::Duration>,
}

impl Drop for ObjStream {
    fn drop(&mut self) {
        // NativeHandle closes on drop; clear so Drop does not double-close.
        self.handle.take();
        self.closed = true;
    }
}

impl GcSized for ObjStream {
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}

impl fmt::Display for ObjStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<stream {:?}>", self.kind)
    }
}

/// Join handle for a spawned OS thread (host `JoinState` lives outside the heap).
pub struct ObjThread {
    pub state: std::sync::Arc<crate::thread::JoinState>,
}

impl GcSized for ObjThread {
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}

impl fmt::Display for ObjThread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<thread>")
    }
}

pub struct ObjSender {
    pub inner: std::sync::Arc<crate::thread::ChannelInner>,
}

impl GcSized for ObjSender {
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}

impl fmt::Display for ObjSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<sender>")
    }
}

pub struct ObjReceiver {
    pub inner: std::sync::Arc<crate::thread::ChannelInner>,
}

impl GcSized for ObjReceiver {
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}

impl fmt::Display for ObjReceiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<receiver>")
    }
}

pub struct ObjThreadMutex {
    pub inner: std::sync::Arc<crate::thread::MutexInner>,
    /// The address of `inner`'s cells (`thread::Atomic`,
    /// `thread::SharedBuffer`), which native code reads and writes in place
    /// ([`MUTEX_CELLS_OFFSET`]). They never move while `inner` lives.
    pub cells: usize,
}

impl ObjThreadMutex {
    pub fn new(inner: std::sync::Arc<crate::thread::MutexInner>) -> Self {
        let cells = inner.cells().as_ptr() as usize;
        Self { inner, cells }
    }
}

/// Where a lock object's [`ObjThreadMutex::cells`] word is, from the object.
pub const MUTEX_CELLS_OFFSET: i32 =
    (std::mem::offset_of!(GcData<ObjThreadMutex>, data) + std::mem::offset_of!(ObjThreadMutex, cells)) as i32;

impl GcSized for ObjThreadMutex {
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}

impl fmt::Display for ObjThreadMutex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<mutex>")
    }
}

pub struct ObjRwLock {
    pub inner: std::sync::Arc<crate::thread::RwLockInner>,
}

impl GcSized for ObjRwLock {
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}

impl fmt::Display for ObjRwLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<rwlock>")
    }
}

impl GcSized for ObjArray {
    const BORN: Born = Born::fixed(RESOURCE_BIRTH[1]);
    const NURSERY: bool = true;

    fn size(&self) -> usize {
        mem::size_of::<Self>() + self.accounted
    }
}

impl GcSized for ObjCoroutine {
    fn size(&self) -> usize {
        // `saved_stack` uses Rust's allocator, not the runtime
        // heap byte counter (same contract as `ObjInstance`).
        mem::size_of::<Self>()
    }
}

impl GcSized for ObjRoot {
    fn size(&self) -> usize {
        mem::size_of::<Self>()
    }
}

impl GcSized for ObjWeak {
    fn size(&self) -> usize {
        mem::size_of::<Self>()
    }
}

impl GcSized for ObjFn {
    const BORN: Born = Born::fixed(RESOURCE_BIRTH[3]);
    const NURSERY: bool = true;

    fn size(&self) -> usize {
        // Vec payloads use Rust's allocator (same as ObjArray elements).
        mem::size_of::<Self>()
    }
}

impl fmt::Display for ObjEnum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.is_tuple() {
            return write!(f, "<variant {}>", self.tag);
        }
        write!(
            f,
            "({})",
            self.payload
                .iter()
                .map(|v| format!("{}", v.as_int()))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

impl fmt::Display for ObjArray {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}]",
            self.iter()
                .map(|v| format!("{}", v.as_int()))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

impl fmt::Display for ObjCoroutine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<coroutine {:?}>", self.state)
    }
}

impl fmt::Display for ObjString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.data)
    }
}

/// Loaded shared library plus cached FFI signatures.
pub struct ObjLibrary {
    pub library: std::sync::Arc<crate::ffi::Library>,
    pub signatures: Vec<RegisteredFunction>,
    pub by_name: std::collections::HashMap<String, usize>,
    /// Callback thunks registered for this library.
    pub closures: Vec<crate::ffi::OwnedClosure>,
    /// A library linked into the executable: its functions' addresses
    /// (`library` is then the process itself).
    pub static_symbols: Option<&'static crate::ffi::StaticLibrary>,
}

/// A declared FFI function and its resolved address.
pub struct RegisteredFunction {
    /// The signature the call path marshals against, kept so an invoke
    /// does not rebuild (and allocate) it.
    pub ffi_sig: crate::ffi::FfiSignature,
    pub prepared: crate::ffi::PreparedCall,
}

impl RegisteredFunction {
    pub fn ffi_signature(&self) -> &crate::ffi::FfiSignature {
        &self.ffi_sig
    }
}

/// C ABI type tags for FFI marshalling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FfiType {
    Int,
    Float,
    String,
    Void,
    Bool,
    Int8,
    Int16,
    Int32,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    Ptr,
    Callback(u32),
    Struct(u32),
    /// `Vec<byte>` buffer, passed as `uint8_t *` and copied back.
    Bytes,
    /// Read-only `string` / `Vec<byte>` view, passed as `const uint8_t *`.
    ConstBytes,
    /// A 32-bit C `float`: a coil `float` narrowed on the way in, widened on
    /// the way out.
    Float32,
    /// `Vec<float32>` buffer, passed as `float *` and copied back unless
    /// its `f32` storage is lent in place.
    Floats32,
    /// `Vec<S>` of `extern struct` `S` (its id): passed as a packed C array
    /// `S *`, the elements C changed written back (#3271).
    Structs(u32),
    /// `readonly Vec<S>`: a packed `const S *`, nothing written back.
    ConstStructs(u32),
    /// `readonly S`: a `const S *` to a copy of the record.
    StructRef(u32),
    /// `mut S`: an `S *` to a copy of the record, C's bytes written back
    /// into its fields (#3272).
    StructMut(u32),
    /// `Vec<intN>`: a packed C array of a sized integer, by its
    /// [`common::tag::INTS`] aux (element tag, `readonly` bit).
    Ints(u32),
    /// `readonly Vec<string>`: a `const char *const *` (#3272).
    Strings,
    /// A fixed-size C array `elem[len]` in an `extern struct` field: the
    /// element's tag (a number or bool) and the length. Its value is a
    /// coil `[T; len]`.
    Array(u32, u32),
}

impl FfiType {
    pub fn from_tag(tag: u32, aux: u32) -> Self {
        use common::tag as t;
        match tag {
            x if x == t::FLOAT => Self::Float,
            x if x == t::STRING => Self::String,
            x if x == t::VOID => Self::Void,
            x if x == t::BOOL => Self::Bool,
            x if x == t::INT8 => Self::Int8,
            x if x == t::INT16 => Self::Int16,
            x if x == t::INT32 => Self::Int32,
            x if x == t::UINT8 => Self::UInt8,
            x if x == t::UINT16 => Self::UInt16,
            x if x == t::UINT32 => Self::UInt32,
            x if x == t::UINT64 => Self::UInt64,
            x if x == t::PTR => Self::Ptr,
            x if x == t::CALLBACK => Self::Callback(aux),
            x if x == t::STRUCT => Self::Struct(aux),
            x if x == t::BYTES => Self::Bytes,
            x if x == t::CONST_BYTES => Self::ConstBytes,
            x if x == t::FLOAT32 => Self::Float32,
            x if x == t::FLOATS32 => Self::Floats32,
            x if x == t::STRUCTS => Self::Structs(aux),
            x if x == t::CONST_STRUCTS => Self::ConstStructs(aux),
            x if x == t::STRUCT_REF => Self::StructRef(aux),
            x if x == t::STRUCT_MUT => Self::StructMut(aux),
            x if x == t::INTS => Self::Ints(aux),
            x if x == t::STRINGS => Self::Strings,
            x if x == t::ARRAY => {
                let (elem, len) = common::decode_array_aux(aux);
                Self::Array(elem, len)
            }
            _ => Self::Int,
        }
    }

    pub fn tag(&self) -> u32 {
        use common::tag as t;
        match self {
            Self::Int => t::INT,
            Self::Float => t::FLOAT,
            Self::String => t::STRING,
            Self::Void => t::VOID,
            Self::Bool => t::BOOL,
            Self::Int8 => t::INT8,
            Self::Int16 => t::INT16,
            Self::Int32 => t::INT32,
            Self::UInt8 => t::UINT8,
            Self::UInt16 => t::UINT16,
            Self::UInt32 => t::UINT32,
            Self::UInt64 => t::UINT64,
            Self::Ptr => t::PTR,
            Self::Callback(_) => t::CALLBACK,
            Self::Struct(_) => t::STRUCT,
            Self::Bytes => t::BYTES,
            Self::ConstBytes => t::CONST_BYTES,
            Self::Float32 => t::FLOAT32,
            Self::Floats32 => t::FLOATS32,
            Self::Structs(_) => t::STRUCTS,
            Self::ConstStructs(_) => t::CONST_STRUCTS,
            Self::StructRef(_) => t::STRUCT_REF,
            Self::StructMut(_) => t::STRUCT_MUT,
            Self::Ints(_) => t::INTS,
            Self::Strings => t::STRINGS,
            Self::Array(..) => t::ARRAY,
        }
    }

    pub fn aux(&self) -> u32 {
        match self {
            Self::Callback(id)
            | Self::Struct(id)
            | Self::Structs(id)
            | Self::ConstStructs(id)
            | Self::StructRef(id)
            | Self::StructMut(id)
            | Self::Ints(id) => *id,
            Self::Array(elem, len) => common::encode_array_aux(*elem, *len).unwrap_or(0),
            _ => 0,
        }
    }

    pub fn is_void(self) -> bool {
        matches!(self, Self::Void)
    }

    /// A C array's `(element type, length)`.
    pub fn as_array(self) -> Option<(FfiType, usize)> {
        match self {
            Self::Array(elem, len) => Some((Self::from_tag(elem, 0), len as usize)),
            _ => None,
        }
    }
}

/// C-layout struct descriptor for pass-by-value FFI.
#[derive(Clone, Debug)]
pub struct CStructLayout {
    pub name: String,
    pub fields: Vec<(String, FfiType)>,
    pub offsets: Vec<usize>,
    pub size: usize,
    pub align: usize,
    /// The record slot of each field: a struct value is a record, its
    /// slots its fields sorted by name.
    pub slots: Vec<usize>,
}

impl CStructLayout {
    pub fn from_archive(layout: &common::CStructLayout) -> Self {
        Self {
            name: layout.name.clone(),
            fields: layout
                .fields
                .iter()
                .map(|(n, enc)| {
                    let (tag, aux) = common::decode_tag_operand(*enc);
                    (n.clone(), FfiType::from_tag(tag, aux))
                })
                .collect(),
            offsets: layout.offsets.iter().map(|&o| o as usize).collect(),
            size: layout.size as usize,
            align: layout.align as usize,
            slots: layout
                .fields
                .iter()
                .map(|(n, _)| layout.fields.iter().filter(|(f, _)| f < n).count())
                .collect(),
        }
    }
}

impl GcSized for ObjLibrary {
    fn size(&self) -> usize {
        mem::size_of::<Self>() + mem::size_of_val(&*self.library)
    }
}

impl fmt::Display for ObjLibrary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "<library at 0x{:x}, {} function(s)>",
            std::sync::Arc::as_ptr(&self.library) as u64,
            self.signatures.len()
        )
    }
}

pub trait GcSized: Sized {
    fn size(&self) -> usize;
    /// The slot this object takes (its kind's layout, but for a wide
    /// instance's, [`ObjInstance::wide_layout`]).
    fn slot_layout(&self) -> Layout {
        Layout::new::<GcData<Self>>()
    }
    /// Once written into its slot (of [`Self::slot_layout`]): settle what
    /// lives in the slot itself (a wide instance's words move to its tail).
    ///
    /// # Safety
    /// `slot` is that slot, written.
    unsafe fn settle(_slot: NonNull<GcData<Self>>) {}
    /// Bump-allocated in a young chunk when the nursery is on.
    const NURSERY: bool = false;
    /// Can hold heap references: an old object of this kind is remembered
    /// when it is born, since it may start out naming young objects.
    const HOLDS_REFS: bool = true;
    /// Class or enum type id, so an object whose type has a `drop` stays
    /// out of the nursery.
    fn finalizer_type_id(&self) -> Option<u32> {
        None
    }
    /// What count an object of this kind is born with under a strategy
    /// that counts only resource objects (the arena).
    const BORN: Born = Born::fixed(RESOURCE_BIRTH[6]);
}

// The fixed and type-erased paths share the build-folded Coil choices.
const RESOURCE_BIRTH: [u8; 7] = *include_bytes!(concat!(env!("OUT_DIR"), "/resource_birth.bin"));

impl Born {
    const fn fixed(uncounted: u8) -> Self {
        if uncounted == 0 { Self::Counted } else { Self::Uncounted }
    }
}

/// [`GcSized::BORN`]: how the count an object is born with is chosen.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Born {
    /// A resource kind (a coroutine, a stream, a handle): counted.
    Counted,
    /// Never a resource: [`super::counting::CountingState::born_header`].
    Uncounted,
    /// Decided per object ([`Heap::born_uncounted`]): an instance, whose
    /// class may have a `drop`, or an object of any kind.
    Decide,
}

/// [`GcHeader::kind`] of the objects native code allocates inline, and of
/// those a share marks (an instance, an array).
pub const KIND_INSTANCE: u8 = 2;
/// [`GcHeader::kind`] of a string ([`StringSlots`]).
pub const KIND_STRING: u8 = 1;
const KIND_ENUM: u8 = 3;
pub const KIND_ARRAY: u8 = 6;

/// [`GcHeader::generation`]: the object lives in a young (nursery) chunk.
pub(crate) const GEN_YOUNG: u8 = 1;


/// The bits of a fresh [`GcHeader`] whose count is `count`, as the one
/// word an allocation stores.
#[inline(always)]
pub(crate) const fn header_word(count: u32) -> u64 {
    // SAFETY: `GcHeader` is `repr(C)`, one word of plain bytes and a u32.
    unsafe { std::mem::transmute::<GcHeader, u64>(GcHeader::with_count(count)) }
}

/// [`header_word`] of an object the tracing collector frees: the immortal
/// count, so no count change touches it, and [`TRACED`].
pub(crate) const fn traced_header_word() -> u64 {
    let header = GcHeader {
        kind: Cell::new(0),
        flags: Cell::new(0),
        generation: Cell::new(0),
        traced: Cell::new(TRACED),
        count: AtomicU32::new(COUNT_IMMORTAL),
    };
    // SAFETY: as in [`header_word`].
    unsafe { std::mem::transmute::<GcHeader, u64>(header) }
}

/// The header's fourth byte on an object the tracing collector frees (a
/// program of the `MarkSweep` strategy makes every object but a resource
/// one so): an immortal count without it is a constant, an interned string
/// or a frozen object, which no sweep touches.
pub const TRACED: u8 = 1;

/// Byte offset of [`TRACED`] in the header word.
pub const TRACED_BYTE: usize = 3;

const _: () = assert!(size_of::<GcHeader>() == size_of::<u64>());

/// Prefix of every managed allocation. Kind reconstructs [`Object`] without
/// a live-address HashSet (`kind == 0` is a free slot). One word: kind,
/// flags and generation bytes, a debug byte, then the reference count.
#[repr(C)]
struct GcHeader {
    kind: Cell<u8>,
    /// [`FLAG_MARKED`], [`FLAG_FRESH`], [`FLAG_SHARED`],
    /// [`FLAG_FINALIZED`], [`FLAG_PINNED`]. Header state: no barrier, and
    /// an evacuation copies it with the slot.
    flags: Cell<u8>,
    /// Nursery bits ([`GEN_YOUNG`], [`GEN_PINNED`]).
    generation: Cell<u8>,
    /// [`TRACED`] on an object the tracing collector frees (memory
    /// strategies step 5), zero otherwise. Also keeps the count 4-aligned
    /// in a one-word header.
    traced: Cell<u8>,
    /// Reference count: the number of places that own this object.
    /// [`COUNT_IMMORTAL`] never changes. Atomic, as threads that share the
    /// object ([`FLAG_XHEAP`]) count it with atomic changes (relaxed loads
    /// and stores otherwise, plain moves).
    count: AtomicU32,
}

/// Marked by the collector's current mark.
pub(super) const FLAG_MARKED: u8 = 1;
/// Copy-on-write: a second place may name this object, so a write copies it
/// first ([`Heap::cow_unique`]). Sticky until the slot is reused.
pub const FLAG_SHARED: u8 = 1 << 2;
/// An instance's or enum's `drop` has been claimed: it never runs twice
/// ([`Object::claim_finalizer`]).
pub(super) const FLAG_FINALIZED: u8 = 1 << 3;
/// Copy-on-write: a name writes this object in place without a test (an
/// alias the compiler pinned it for, `CowPin`), so a share copies it
/// instead of setting [`FLAG_SHARED`] ([`Heap::cow_share`]). A pinned
/// object is never shared.
pub const FLAG_PINNED: u8 = 1 << 4;
/// A `gc::weak` handle names this object: its release clears them
/// ([`Heap::clear_weaks_to`]).
pub(super) const FLAG_WEAK_TARGET: u8 = 1 << 5;
/// Reachable from more than one thread's heap: every thread, its owner's
/// too, counts it atomically, and a thread that takes its last owner hands
/// it to the owning heap to free ([`super::remote_free`]). Set before the
/// object is reachable from another heap and never cleared while it lives
/// (B2 of `docs/internals/send-sync.md`).
pub const FLAG_XHEAP: u8 = 1 << 6;

/// A count that never changes: interned and constant objects that live as
/// long as the program.
pub const COUNT_IMMORTAL: u32 = u32::MAX;

/// What a heap of the tracing strategy allocates between two traces in the
/// `rc-check` build ([`Heap::cycles_due`]).
#[cfg(feature = "rc-check")]
pub(crate) const RC_CHECK_TRACE_BYTES: usize = 64 * 1024;

/// A kind's name, as the leak report, the count check and a debugger's
/// `info memory` print it.
pub(crate) fn kind_name(obj: Object) -> &'static str {
    counting::rc::kind_name(obj)
}

/// What [`Heap::cow_share`] did with a word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CowShare {
    /// Not a class instance or an array: left as it is.
    Untouched,
    /// The object's shared flag is set; the word names it still.
    Marked,
    /// The object is pinned: the new name takes this copy of it.
    Copied(Value),
}

/// Byte offset of a header's kind byte ([`GcHeader::kind`]): what
/// [`Object::from_header`] reads, and native code's inline share
/// (#2506, `coil-native`).
pub const HEADER_KIND_OFFSET: i32 = std::mem::offset_of!(GcHeader, kind) as i32;
/// Byte offset of a header's flags byte ([`GcHeader::flags`]): native code's
/// inline share sets [`FLAG_SHARED`] there, and its `CowPin` / `CowUnpin`
/// set and clear [`FLAG_PINNED`].
pub const HEADER_FLAGS_OFFSET: i32 = std::mem::offset_of!(GcHeader, flags) as i32;

/// Byte offset of [`Heap`]'s inline free gate, a byte (`Heap::free_gate`):
/// native code frees a string inline only while it is non-zero.
pub const HEAP_FREE_GATE_OFFSET: i32 = std::mem::offset_of!(Heap, free_gate) as i32;
/// Byte offset of [`Heap`]'s `freed_early` flag, a byte native code's
/// inline free sets as the runtime's does.
pub const HEAP_FREED_EARLY_OFFSET: i32 = std::mem::offset_of!(Heap, freed_early) as i32;
/// Byte offsets of [`Heap`]'s plain class table's address and length.
pub const HEAP_CLASS_PLAIN_OFFSET: i32 = std::mem::offset_of!(Heap, class_plain_at) as i32;
pub const HEAP_CLASS_PLAIN_LEN_OFFSET: i32 = std::mem::offset_of!(Heap, class_plain_len) as i32;

/// Byte offset of [`Heap`]'s unit-variant table: `tag` below
/// [`UNIT_ENUM_FAST`] reads the shared immortal variant at `8 * tag` past it,
/// `0` until [`Heap::immortal_unit_enum`] made it.
pub const HEAP_UNIT_ENUMS_OFFSET: i32 = std::mem::offset_of!(Heap, unit_enums) as i32;
/// Byte offset of [`Heap`]'s pointer to the published chunk span's
/// `[lo, hi)` words: native code's object test reads it for a word outside
/// the heap's own span, in a program that spawns threads.
pub const HEAP_PUBLISHED_SPAN_OFFSET: i32 = std::mem::offset_of!(Heap, published_span) as i32;
/// Offsets of the heap's chunk span `[lo, hi)`: every object lies in it.
pub const HEAP_SLAB_LO_OFFSET: i32 = (std::mem::offset_of!(Heap, slab) + super::slab::SLAB_LO_OFFSET) as i32;
pub const HEAP_SLAB_HI_OFFSET: i32 = (std::mem::offset_of!(Heap, slab) + super::slab::SLAB_HI_OFFSET) as i32;
/// Offset of the pointer to the open region's cursors (step 4c).
pub const HEAP_REGION_BUMPS_OFFSET: i32 = (std::mem::offset_of!(Heap, slab) + super::slab::SLAB_REGION_BUMPS_OFFSET) as i32;

/// Byte offset of a header's reference count ([`GcHeader::count`]), a
/// 32-bit word.
pub const HEADER_COUNT_OFFSET: i32 = std::mem::offset_of!(GcHeader, count) as i32;

/// A string object holding `text` as an executable on the runtime written
/// in Coil places it in its (writable) data (docs/internals/coil-runtime-aot.md):
/// immortal and shared, so no count change touches it and a write copies
/// it first, its hash not yet computed. Its bytes, and for a text too long
/// to hold inline the offset of the word that holds the address of the
/// text's bytes (the executable points it at its own copy).
pub fn static_string_image(text: &str) -> (Vec<u8>, Option<usize>) {
    let obj = GcData::new(ObjString::from_data(super::StrData::copy_of(text)));
    obj.set_kind(KIND_STRING);
    obj.header.count.store(COUNT_IMMORTAL, Ordering::Relaxed);
    obj.header.set_flag(FLAG_SHARED, true);
    let n = std::mem::size_of::<GcData<ObjString>>();
    // SAFETY: `obj` is `n` initialized bytes (no padding in its layout
    // that is read: the image is copied as the runtime would see it).
    let bytes = unsafe { std::slice::from_raw_parts((&raw const obj).cast::<u8>(), n) }.to_vec();
    let at = (text.len() > super::strbuf::INLINE_MAX).then(|| {
        let ptr = obj.data.data.as_str().as_ptr() as u64;
        bytes.chunks_exact(8).position(|w| u64::from_le_bytes(w.try_into().expect("a word")) == ptr).map(|i| 8 * i)
    });
    match at {
        Some(None) => panic!("a string object's text has no address word"),
        Some(Some(at)) => (bytes, Some(at)),
        None => (bytes, None),
    }
}

/// The value of layout entry `which` (`common::memory_layout`'s indices)
/// in this runtime: what `mem::raw::layout(which)` gives a strategy's
/// hooks, and what native code makes of it. `-1` for no entry.
pub fn layout_value(which: i64) -> i64 {
    use crate::native as n;
    use common::memory_layout as l;
    match which {
        l::HEADER_COUNT => HEADER_COUNT_OFFSET as i64,
        l::HEADER_FLAGS => HEADER_FLAGS_OFFSET as i64,
        l::FLAG_XHEAP => FLAG_XHEAP as i64,
        l::COUNT_IMMORTAL => COUNT_IMMORTAL as i64,
        l::HEAP_SLAB_LO => HEAP_SLAB_LO_OFFSET as i64,
        l::HEAP_SLAB_HI => HEAP_SLAB_HI_OFFSET as i64,
        l::HEAP_PUBLISHED_SPAN => HEAP_PUBLISHED_SPAN_OFFSET as i64,
        l::COUNTS_GATE => n::COUNTS_INLINE_GATE as i64,
        l::COUNTS_FIN_WORDS => n::COUNTS_FIN_WORDS as i64,
        l::COUNTS_FIN_LEN => n::COUNTS_FIN_LEN as i64,
        l::COUNTS_ALLOC_BYTES => n::COUNTS_ALLOC_BYTES as i64,
        l::COUNTS_LIVE => n::COUNTS_LIVE_COUNT as i64,
        l::BUMP_NEXT => n::BUMP_NEXT as i64,
        l::BUMP_END => n::BUMP_END as i64,
        l::BUMP_FREE => n::BUMP_FREE as i64,
        l::BUMP_BYTES => n::BUMP_BYTES as i64,
        l::BUMP_FREE_LINK => n::BUMP_FREE_LINK as i64,
        l::HEAP_REGION_BUMPS => HEAP_REGION_BUMPS_OFFSET as i64,
        l::HEAP_FREE_GATE => HEAP_FREE_GATE_OFFSET as i64,
        l::HEAP_FREED_EARLY => HEAP_FREED_EARLY_OFFSET as i64,
        l::HEADER_KEEP => inline::string_free().header_keep as i64,
        l::STRING_HEADER_MASK => inline::string_free().header_mask as i64,
        l::STRING_HEADER_WANT => inline::string_free().header_want as i64,
        l::STRING_CLASS => i64::from(inline::string_free().class),
        l::STRING_SIZE => i64::from(inline::string_free().size),
        l::STRING_TAG_AT => i64::from(inline::string_free().tag_at),
        l::STRING_INLINE_TAG => i64::from(inline::string_free().inline_tag),
        l::STRING_SHARED_TAG => i64::from(inline::string_free().shared_tag),
        l::STRING_BUF_AT => i64::from(inline::string_free().buf_at),
        l::STRING_ACCOUNTED_AT => i64::from(inline::string_free().accounted_at),
        l::STRING_REFS_AT => i64::from(inline::string_free().refs_at),
        l::ENUM_HEADER_WANT => inline::enum_free().header_want as i64,
        l::ENUM_TYPE_ID_AT => i64::from(inline::enum_free().type_id_at),
        l::STORE_TAG_AT => i64::from(inline::product_slots().storage_at),
        l::STORE_INLINE_TAG => i64::from(inline::product_slots().inline_tag),
        l::STORE_LEN_AT => i64::from(inline::product_slots().inline_len_at),
        l::STORE_KINDS_AT => i64::from(inline::enum_free().kinds_at),
        l::STORE_SLOTS_AT => i64::from(inline::product_slots().inline_slots_at),
        l::ENUM_CLASS => i64::from(inline::enum_free().class),
        l::ENUM_SIZE => i64::from(inline::enum_free().size),
        l::INSTANCE_HEADER_WANT => inline::instance_free().header_want as i64,
        l::INSTANCE_TYPE_ID_AT => i64::from(inline::instance_free().type_id_at),
        l::INSTANCE_CLASS => i64::from(inline::instance_free().class),
        l::INSTANCE_SIZE => i64::from(inline::instance_free().size),
        l::HEAP_CLASS_PLAIN => HEAP_CLASS_PLAIN_OFFSET as i64,
        l::HEAP_CLASS_PLAIN_LEN => HEAP_CLASS_PLAIN_LEN_OFFSET as i64,
        l::RECORD_TYPE_BASE => i64::from(common::RECORD_TYPE_ID_BASE),
        l::RECORD_TYPE_END => i64::from(common::RECORD_TYPE_ID_END),
        l::HEAP_CLASS_WIDE => std::mem::offset_of!(Heap, class_wide_at) as i64,
        l::STORE_SPILL_TAG => inline::product_slots().spill_tag as i64,
        l::STORE_SPILL_PTR_AT => inline::product_slots().spill_ptr_at as i64,
        l::STORE_SPILL_LEN_AT => inline::product_slots().spill_len_at as i64,
        l::STORE_SPILL_CAP_AT => inline::wide_free().0 as i64,
        l::STORE_SPILL_KINDS_AT => inline::wide_free().1 as i64,
        l::WIDE_TAIL_AT => size_of::<GcData<ObjInstance>>() as i64,
        l::WIDE_EXCLUDED_FLAGS => i64::from(FLAG_SHARED | FLAG_PINNED | FLAG_FINALIZED),
        l::WIDE_CLASS => inline::wide_free().2 as i64,
        l::WIDE_SIZE => inline::wide_free().3 as i64,
        l::TABLE_SEGS => super::slab::TABLE_SEGS as i64,
        l::TABLE_LEN => super::slab::TABLE_LEN as i64,
        l::TABLE_LO => super::slab::TABLE_LO as i64,
        l::TABLE_HI => super::slab::TABLE_HI as i64,
        l::TABLE_ROOT => super::slab::TABLE_ROOT as i64,
        l::CHUNK_BYTES => super::slab::CHUNK_BYTES as i64,
        l::CHUNK_INDEX => super::slab::CHUNK_INDEX as i64,
        l::CHUNK_SLOT_SIZE => super::slab::CHUNK_SLOT_SIZE as i64,
        l::BUMP_USED => std::mem::offset_of!(super::Bump, used) as i64,
        l::BUMP_SPARE => std::mem::offset_of!(super::Bump, spare) as i64,
        l::CHUNK_PTR => super::slab::CHUNK_PTR_OFFSET as i64,
        l::CHUNK_LINK => super::slab::CHUNK_LINK_OFFSET as i64,
        l::CHUNK_FIRST => super::slab::CHUNK_FIRST_OFFSET as i64,
        l::CHUNK_END => super::slab::CHUNK_END_OFFSET as i64,
        l::CTX_BAIL => std::mem::offset_of!(n::NativeCtx, bail) as i64,
        l::CTX_STACK_LIMIT => std::mem::offset_of!(n::NativeCtx, stack_limit) as i64,
        l::CTX_TRAP => std::mem::offset_of!(n::NativeCtx, trap) as i64,
        l::CTX_TRACE => std::mem::offset_of!(n::NativeCtx, trace) as i64,
        l::CTX_CALLS => std::mem::offset_of!(n::NativeCtx, calls) as i64,
        l::CTX_STATICS => std::mem::offset_of!(n::NativeCtx, statics) as i64,
        l::BAIL_PANIC => n::BAIL_PANIC as i64,
        l::TRAP_HELPER => n::TRAP_HELPER as i64,
        l::NO_SITE => n::NO_SITE as i64,
        l::CTX_STRING_CACHE => std::mem::offset_of!(n::NativeCtx, string_cache) as i64,
        l::CTX_HEAP..l::ENTRIES => rt_layout_value(which),
        _ => -1,
    }
}

/// [`layout_value`] of the entries only the runtime written in Coil reads
/// (`docs/internals/coil-runtime-aot.md`, step 2).
fn rt_layout_value(which: i64) -> i64 {
    use crate::native as n;
    use common::memory_layout as l;
    let a = array_slots();
    let lanes = rt_lanes_slots();
    let s = string_slots();
    let owned_cap = {
        let bytes = byte_array_layout();
        let v = super::strbuf::view_layout(bytes.words);
        // The owned text's `RawBuf<u8>` sits where its pointer's word
        // does, less the pointer's offset in it.
        let base = v.owned_ptr_at as u32 - bytes.words[0];
        s.data_tag_at + base + bytes.words[2]
    };
    let data = std::mem::offset_of!(GcData<ObjArray>, data);
    let x = match which {
        l::CTX_HEAP => std::mem::offset_of!(n::NativeCtx, heap),
        l::CTX_ALLOC_COUNTS => std::mem::offset_of!(n::NativeCtx, alloc_counts),
        l::CTX_ALLOC_BUMPS => std::mem::offset_of!(n::NativeCtx, alloc_bumps),
        l::CTX_RT => std::mem::offset_of!(n::NativeCtx, rt),
        l::CTX_GC_DUE => std::mem::offset_of!(n::NativeCtx, gc_due),
        l::CTX_RET_HI => std::mem::offset_of!(n::NativeCtx, ret_hi),
        l::GEN_YOUNG => usize::from(GEN_YOUNG),
        l::ARRAY_SIZE => size_of::<GcData<ObjArray>>(),
        l::ARRAY_DATA_AT => a.data_at as usize,
        l::ARRAY_WORDS_TAG => usize::from(a.words_tag),
        l::ARRAY_PTR_AT => a.ptr_at as usize,
        l::ARRAY_LEN_AT => a.len_at as usize,
        l::ARRAY_CAP_AT => a.cap_at as usize,
        l::ARRAY_BYTES_TAG => usize::from(a.bytes_tag),
        l::ARRAY_BYTES_PTR_AT => a.bytes_ptr_at as usize,
        l::ARRAY_BYTES_LEN_AT => a.bytes_len_at as usize,
        l::ARRAY_BYTES_CAP_AT => a.bytes_cap_at as usize,
        l::ARRAY_SINGLES_TAG => usize::from(a.singles_tag),
        l::ARRAY_SINGLES_PTR_AT => a.singles_ptr_at as usize,
        l::ARRAY_SINGLES_LEN_AT => a.singles_len_at as usize,
        l::ARRAY_SINGLES_CAP_AT => a.singles_cap_at as usize,
        l::ARRAY_LANES_TAG => usize::from(lanes.0),
        l::ARRAY_LANES_PTR_AT => lanes.1[0] as usize,
        l::ARRAY_LANES_LEN_AT => lanes.1[1] as usize,
        l::ARRAY_LANES_CAP_AT => lanes.1[2] as usize,
        l::ARRAY_REFS_AT => a.refs_at as usize,
        l::ARRAY_ELEM_KIND_AT => data + std::mem::offset_of!(ObjArray, elem_kind),
        l::ARRAY_STRIDE_AT => data + std::mem::offset_of!(ObjArray, stride),
        l::ARRAY_TAG_MASK_AT => data + std::mem::offset_of!(ObjArray, tag_mask),
        l::ARRAY_ACCOUNTED_AT => data + std::mem::offset_of!(ObjArray, accounted),
        l::STRING_HASH_AT => s.hash_at as usize,
        l::STRING_INLINE_LEN_AT => s.inline_len_at as usize,
        l::STRING_INLINE_BYTES_AT => s.inline_bytes_at as usize,
        l::STRING_OWNED_TAG => usize::from(s.owned_tag),
        l::STRING_OWNED_PTR_AT => s.owned_ptr_at as usize,
        l::STRING_OWNED_LEN_AT => s.owned_len_at as usize,
        l::STRING_OWNED_CAP_AT => owned_cap as usize,
        l::STRING_SHARED_START_AT => s.shared_start_at as usize,
        l::STRING_SHARED_LEN_AT => s.shared_len_at as usize,
        l::STRING_SHARED_BYTES_AT => s.shared_bytes_at as usize,
        l::STRING_INLINE_MAX => super::strbuf::INLINE_MAX,
        l::ENUM_TAG_AT => inline::product_slots().enum_tag_at as usize,
        l::PRODUCT_TAG => return i64::from(common::PRODUCT_TAG),
        l::INLINE_CLASSES => inline::inline_class_slots().len(),
        l::FLAG_SHARED => return i64::from(FLAG_SHARED),
        l::FLAG_PINNED => return i64::from(FLAG_PINNED),
        l::FLAG_FINALIZED => return i64::from(FLAG_FINALIZED),
        l::CTX_HASH_SEED => n::NATIVE_CTX_HASH_SEED as usize,
        l::STRING_HASH_SET => return HASH_SET as i64,
        l::CTX_GC_EPOCH => n::NATIVE_CTX_GC_EPOCH as usize,
        l::CTX_GEN_HOMES => n::NATIVE_CTX_GEN_HOMES as usize,
        l::CTX_GEN_MASK => n::NATIVE_CTX_GEN_MASK as usize,
        l::CORO_STATE_AT => CORO_STATE_OFFSET as usize,
        l::CORO_DONE => return CoroState::Done as i64,
        l::CTX_STRINGS_LEN => n::NATIVE_CTX_STRINGS_LEN as usize,
        l::CTX_BYTES => size_of::<n::NativeCtx>(),
        l::COUNTS_BYTES => size_of::<HeapCounts>(),
        l::CTX_STATICS_LEN => std::mem::offset_of!(n::NativeCtx, statics_len),
        l::MUTEX_CELLS => MUTEX_CELLS_OFFSET as usize,
        _ => return -1,
    };
    x as i64
}

/// A lane array's storage discriminant and its words' pointer, length and
/// capacity offsets from the object's address.
fn rt_lanes_slots() -> (u8, [u32; 3]) {
    let data = std::mem::offset_of!(GcData<ObjArray>, data) as u32;
    let mut words = Vec::with_capacity(6);
    words.extend([Value::from(1_i64), Value::from(2_i64)]);
    let a = ObjArray::from_lanes(words, 2, 0);
    // SAFETY: `repr(u8)`: the discriminant is the first byte.
    let tag = unsafe { *std::ptr::from_ref(&a.data).cast::<u8>() };
    let ArrayData::Lanes { words } = &a.data else { unreachable!("a lane array") };
    (tag, vec_slots(std::ptr::from_ref(&a).cast(), words).map(|o| data + o))
}

// Native code reads and writes the kind and the flags as bytes.
const _: () = assert!(std::mem::size_of::<Cell<u8>>() == 1);
// The header stays one word, so no slot grows.
const _: () = assert!(std::mem::size_of::<GcHeader>() == 8);
const _: () = assert!(HEADER_COUNT_OFFSET == 4);
const _: () = assert!(std::mem::offset_of!(GcData<u64>, data) == 8);
const _: () = assert!(HEADER_FLAGS_OFFSET != HEADER_KIND_OFFSET);

#[repr(C)]
pub struct GcData<T> {
    header: GcHeader,
    data: T,
}

impl GcHeader {
    const fn new() -> Self {
        Self::with_count(0)
    }

    const fn with_count(count: u32) -> Self {
        Self {
            kind: Cell::new(0),
            flags: Cell::new(0),
            generation: Cell::new(0),
            traced: Cell::new(0),
            count: AtomicU32::new(count),
        }
    }

    #[inline]
    const fn flag(&self, f: u8) -> bool {
        self.flags.get() & f != 0
    }

    #[inline]
    fn set_flag(&self, f: u8, on: bool) {
        let v = self.flags.get();
        self.flags.set(if on { v | f } else { v & !f });
    }

    /// Set or clear `f`, returning whether it was set.
    #[inline]
    fn replace_flag(&self, f: u8, on: bool) -> bool {
        let was = self.flag(f);
        self.set_flag(f, on);
        was
    }
}

impl<T> GcData<T> {
    pub const fn new(data: T) -> Self {
        Self {
            header: GcHeader::new(),
            data,
        }
    }

    fn set_kind(&self, kind: u8) {
        self.header.kind.set(kind);
    }

    pub const fn is_marked(&self) -> bool {
        self.header.flag(FLAG_MARKED)
    }

    pub fn mark(&self) -> bool {
        let is_not_marked = !self.header.flag(FLAG_MARKED);
        if is_not_marked {
            self.header.set_flag(FLAG_MARKED, true);
        }
        is_not_marked
    }

    pub fn unmark(&self) {
        self.header.set_flag(FLAG_MARKED, false);
    }
}

impl<T> AsRef<T> for GcData<T> {
    fn as_ref(&self) -> &T {
        &self.data
    }
}

impl<T> AsMut<T> for GcData<T> {
    fn as_mut(&mut self) -> &mut T {
        #[cfg(any(debug_assertions, feature = "rc-check"))]
        self.check_owner_write();
        &mut self.data
    }
}

#[cfg(any(debug_assertions, feature = "rc-check"))]
impl<T> GcData<T> {
    /// Inside a job on a published heap, a payload write must not target
    /// an object another published heap owns ([`OwnerWriteScope`]). Every
    /// runtime payload write reaches the object through [`AsMut::as_mut`]
    /// (directly or via [`Gc::payload_mut`]), so this one check covers
    /// field stores, index stores, pushes, `may_hold_refs` and resize
    /// bookkeeping.
    #[inline]
    fn check_owner_write(&self) {
        let me = WRITE_OWNER.try_with(Cell::get).unwrap_or(0);
        if me != 0 {
            let addr = std::ptr::from_ref(self) as u64;
            if let Some(owner) = super::published_owner(addr)
                && owner != me
            {
                owner_write_violation(addr, owner, me);
            }
        }
    }
}

/// Header bytes charged to the collection trigger per object. The header
/// shrank to one word when the intrusive `next` link went away; charging
/// the old three words keeps collection pacing (cycles per object) as it
/// was, so the smaller header lowers the peak instead of delaying GC.
const PACED_HEADER_BYTES: usize = 24;

impl<T: GcSized> GcSized for GcData<T> {
    fn size(&self) -> usize {
        PACED_HEADER_BYTES + self.data.size()
    }
}

impl<T: GcSized + Copy> GcSized for Cell<T> {
    fn size(&self) -> usize {
        self.get().size()
    }
}

/// `CString::new` rejected an interior NUL. No extra payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteriorNul;

pub struct Gc<T> {
    ptr: NonNull<GcData<T>>,
}

impl<T> Gc<T> {
    fn from_slot(ptr: NonNull<GcData<T>>) -> Self {
        Self { ptr }
    }

    /// Drop `T` and poison the header. The slot stays mapped for reuse.
    #[inline]
    unsafe fn recycle(self) {
        let p = self.ptr.as_ptr();
        unsafe {
            ptr::drop_in_place(&mut (*p).data);
            (*p).header.kind.set(0);
            // Every flag but the finalizer's claim, as before the flags
            // shared a byte.
            (*p).header.flags.set((*p).header.flags.get() & FLAG_FINALIZED);
            (*p).header.generation.set(0);
            (*p).header.traced.set(0);
            (*p).header.count.store(0, Ordering::Relaxed);
        }
    }

    #[must_use]
    pub fn ptr_eq(lhs: Self, rhs: Self) -> bool {
        lhs.ptr.eq(&rhs.ptr)
    }

    #[must_use]
    pub const fn as_ptr(&self) -> *const GcData<T> {
        self.ptr.as_ptr()
    }

    unsafe fn from_addr(addr: u64) -> Self {
        Self {
            ptr: unsafe { NonNull::new_unchecked(addr as *mut GcData<T>) },
        }
    }

    /// Mutable access to the inner payload (single-threaded runtime only).
    #[allow(clippy::mut_from_ref)] // `Gc<T>` is a copyable slot handle; the runtime mutates the payload through shared `&self`
    pub fn payload_mut(&self) -> &mut T {
        unsafe {
            let ptr = self.ptr.as_ptr().cast::<GcData<T>>();
            (*ptr).as_mut()
        }
    }
}

impl<T: GcSized> GcSized for Gc<T> {
    fn size(&self) -> usize {
        self.deref().size()
    }
}

impl<T> ops::Deref for Gc<T> {
    type Target = GcData<T>;

    fn deref(&self) -> &Self::Target {
        unsafe { self.ptr.as_ref() }
    }
}

impl<T> ops::DerefMut for Gc<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { self.ptr.as_mut() }
    }
}

impl<T> Copy for Gc<T> {}
impl<T> Clone for Gc<T> {
    fn clone(&self) -> Self {
        *self
    }
}

// Open-addressing hash table keyed by interned strings.

use std::{alloc, cell::UnsafeCell, marker::PhantomData};

use common::Value;

pub struct Table<V>(UnsafeCell<Store<V>>);

impl<V> Default for Table<V> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<V> Table<V> {
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self(UnsafeCell::new(Store::new()))
    }

    #[inline]
    pub fn len(&self) -> usize {
        let store = unsafe { &*self.0.get() };
        store.lives
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        let store = unsafe { &*self.0.get() };
        store.cap
    }

    #[inline]
    pub fn get(&self, key: RefString) -> Option<V>
    where
        V: Copy,
    {
        let store = unsafe { &*self.0.get() };
        store.get(key)
    }

    #[inline]
    pub fn find(&self, s: &str, hash: u32) -> Option<RefString> {
        let store = unsafe { &*self.0.get() };
        store.find(s, hash)
    }

    #[inline]
    pub fn insert(&self, key: RefString, val: V) -> Option<V> {
        let store = unsafe { &mut *self.0.get() };
        store.insert(key, val)
    }

    #[inline]
    pub fn remove(&self, key: RefString) -> Option<V> {
        let store = unsafe { &mut *self.0.get() };
        store.remove(key)
    }

    #[inline]
    pub fn iter(&self) -> Iter<'_, V>
    where
        V: Copy,
    {
        let store = unsafe { &*self.0.get() };
        store.into_iter()
    }
}

pub struct Iter<'store, V> {
    ptr: NonNull<Entry<V>>,
    idx: usize,
    cap: usize,
    marker: PhantomData<&'store Store<V>>,
}

impl<V> Iterator for Iter<'_, V>
where
    V: Copy,
{
    type Item = (RefString, V);

    fn next(&mut self) -> Option<Self::Item> {
        while self.idx < self.cap {
            let entry = unsafe { &*self.ptr.as_ptr().add(self.idx) };
            self.idx += 1;
            if let Entry::Live(x) = entry {
                return Some((x.key, x.val));
            }
        }
        None
    }
}

struct Store<V> {
    lives: usize,
    deads: usize,
    cap: usize,
    ptr: NonNull<Entry<V>>,
}

impl<V> Drop for Store<V> {
    fn drop(&mut self) {
        if self.cap > 0 {
            let entries = NonNull::slice_from_raw_parts(self.ptr, self.cap);
            unsafe {
                NonNull::drop_in_place(entries);
                Self::dealloc(self.ptr, self.cap);
            }
        }
    }
}

impl<'store, V> IntoIterator for &'store Store<V>
where
    V: Copy,
{
    type Item = (RefString, V);

    type IntoIter = Iter<'store, V>;

    fn into_iter(self) -> Self::IntoIter {
        Self::IntoIter {
            ptr: self.ptr,
            idx: 0,
            cap: self.cap,
            marker: PhantomData,
        }
    }
}

impl<V> Store<V> {
    const fn new() -> Self {
        Self {
            ptr: NonNull::dangling(),
            cap: 0,
            lives: 0,
            deads: 0,
        }
    }

    fn get(&self, key: RefString) -> Option<V>
    where
        V: Copy,
    {
        if self.lives == 0 {
            return None;
        }
        let entry_ptr = unsafe { Self::probe(self.cap, self.ptr, key) };
        let entry = unsafe { entry_ptr.as_ref() };
        let Entry::Live(e) = entry else {
            return None;
        };
        Some(e.val)
    }

    fn find(&self, s: &str, hash: u32) -> Option<RefString> {
        if self.lives == 0 {
            return None;
        }
        let mut index = hash as usize & (self.cap - 1);
        loop {
            let entry_ptr = unsafe { self.ptr.add(index) };
            let entry = unsafe { entry_ptr.as_ref() };
            match entry {
                Entry::Free => return None,
                Entry::Live(entry) if coil_simd::bytes::eq(entry.key.as_ref().data.as_bytes(), s.as_bytes()) => {
                    return Some(entry.key);
                }
                _ => {}
            }
            index = (index + 1) & (self.cap - 1);
        }
    }

    fn insert(&mut self, key: RefString, val: V) -> Option<V> {
        if self.lives + self.deads >= self.cap * 3 / 4 {
            self.resize();
        }
        let mut entry_ptr = unsafe { Self::probe(self.cap, self.ptr, key) };
        let entry = unsafe { entry_ptr.as_mut() };
        match mem::replace(entry, Entry::Live(EntryInner { key, val })) {
            Entry::Free => {
                self.lives += 1;
                None
            }
            Entry::Dead => {
                self.lives += 1;
                self.deads -= 1;
                None
            }
            Entry::Live(e) => Some(e.val),
        }
    }

    fn remove(&mut self, key: RefString) -> Option<V> {
        if self.lives == 0 {
            return None;
        }
        let mut entry_ptr = unsafe { Self::probe(self.cap, self.ptr, key) };
        let entry = unsafe { entry_ptr.as_mut() };
        let Entry::Live(entry_old) = mem::replace(entry, Entry::Dead) else {
            return None;
        };
        self.lives -= 1;
        self.deads += 1;
        Some(entry_old.val)
    }

    unsafe fn probe(cap: usize, ptr: NonNull<Entry<V>>, key: RefString) -> NonNull<Entry<V>> {
        let mut dead = None;
        let mut index = key.as_ref().hash_code() as usize & (cap - 1);
        loop {
            let entry_ptr = unsafe { ptr.add(index) };
            match unsafe { entry_ptr.as_ref() } {
                Entry::Free => {
                    return dead.unwrap_or(entry_ptr);
                }
                Entry::Dead if dead.is_none() => {
                    dead = Some(entry_ptr);
                }
                Entry::Live(e) if Gc::ptr_eq(e.key, key) => {
                    return entry_ptr;
                }
                _ => {}
            }
            index = (index + 1) & (cap - 1);
        }
    }

    fn resize(&mut self) {
        let new_cap = self
            .cap
            .checked_mul(2)
            .expect("capacity does not overflow")
            .max(8);

        let new_ptr = Self::alloc(new_cap);
        if self.cap > 0 {
            for i in 0..self.cap {
                let old_entry_ptr = unsafe { self.ptr.add(i) };
                if let Entry::Live(e) = unsafe { old_entry_ptr.as_ref() } {
                    let new_entry_ptr = unsafe { Self::probe(new_cap, new_ptr, e.key) };
                    unsafe {
                        NonNull::swap(old_entry_ptr, new_entry_ptr);
                    }
                }
            }
            unsafe {
                Self::dealloc(self.ptr, self.cap);
            }
        }
        self.deads = 0;
        self.cap = new_cap;
        self.ptr = new_ptr;
    }

    fn layout(cap: usize) -> alloc::Layout {
        alloc::Layout::array::<Entry<V>>(cap).expect("a valid array layout")
    }

    fn alloc(cap: usize) -> NonNull<Entry<V>> {
        let layout = Self::layout(cap);
        let nullable = unsafe { alloc::alloc(layout) };
        let Some(ptr) = NonNull::new(nullable.cast()) else {
            alloc::handle_alloc_error(layout);
        };
        for i in 0..cap {
            unsafe {
                ptr.add(i).write(Entry::Free);
            }
        }
        ptr
    }

    unsafe fn dealloc(ptr: NonNull<Entry<V>>, cap: usize) {
        unsafe {
            std::alloc::dealloc(ptr.as_ptr().cast(), Self::layout(cap));
        }
    }
}

enum Entry<V> {
    Free,
    Dead,
    Live(EntryInner<V>),
}

struct EntryInner<V> {
    key: RefString,
    val: V,
}



#[path = "nursery.rs"]
mod nursery;

#[path = "region.rs"]
mod region;

#[path = "inline.rs"]
mod inline;
pub use inline::{InlineObject, InlineShape, ProductSlots, StringAlloc, StringFree, inline_class_slots, inline_object, product_slots, layout_fingerprint, string_alloc, string_free};

#[path = "counting/mod.rs"]
pub(crate) mod counting;
pub(crate) use counting::rc::rc_leaks_shown;

#[path = "tracing.rs"]
mod tracing;

#[path = "snapshot.rs"]
mod snapshot;
pub use snapshot::SnapRoot;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_release_plans_follow_layout_and_registration() {
        use common::{WORD_BYTE, WORD_POINTER, WORD_SCALAR};
        let mut heap = thread_heap();
        let mut rows = vec![Box::<[u8]>::default(); 11];
        rows[2] = Box::new([WORD_POINTER, WORD_BYTE, WORD_SCALAR, WORD_SCALAR, WORD_POINTER]);
        rows[4] = Box::new([WORD_POINTER; 8]);
        rows[6] = Box::new([WORD_POINTER; 9]);
        rows[8] = Box::new([WORD_POINTER, WORD_BYTE, 0, WORD_SCALAR, WORD_POINTER]);
        rows[10] = Box::new([WORD_SCALAR; 4]);
        heap.set_class_word_kinds(rows.into());
        assert_eq!(heap.class_wide[2], (5 << 16) | 0x25e);
        assert_eq!(heap.class_wide[4], (8 << 16) | 0xaaaa);
        assert!(heap.class_wide[5..].iter().all(|&plan| plan == 0));
        assert_eq!(heap.class_plain[2], 0);
        assert_eq!(heap.class_plain[10], 0x55);
        heap.register_identity_type(1);
        assert_eq!(heap.class_wide[2], 0);
        heap.register_finalizer_type(2);
        assert_eq!(heap.class_wide[2], 0);
        assert_eq!(heap.class_wide[4], 0);
        heap.clear_finalizer_types();
        assert_ne!(heap.class_wide[2], 0);
        assert_ne!(heap.class_wide[4], 0);
    }

    /// An instance of a class with no `drop` holding `slots`.
    fn cow_instance(heap: &mut Heap, slots: Vec<Value>) -> Object {
        heap.alloc(ObjInstance::with_slots(5, slots), Object::Instance).0
    }

    fn slot_of(heap: &Heap, obj: u64, i: usize) -> Value {
        let Some(Object::Instance(gc)) = heap.find_object_by_addr(obj) else { panic!("an instance") };
        gc.as_ref().slot(i).expect("a slot")
    }

    #[test]
    fn program_options_follow_empty_heaps_and_respect_host_limits() {
        let mut heap = thread_heap();
        heap.set_byte_cap(8000);
        heap.set_memory_options(common::MemoryOptions { capacity: 9000, gc_threshold: 100, growth_factor: 3, max_depth: 4 });
        assert_eq!(heap.byte_cap(), 8000);
        let mut empty = heap.emptied();
        assert_eq!(empty.options, heap.options);
        assert_eq!(empty.gc_next_threshold, 100);
        empty.counts.alloc_bytes = 500;
        empty.cycles_ran();
        assert_eq!(empty.gc_next_threshold, 1500);
        empty.counts.alloc_bytes = 0;
        empty.set_byte_cap(10000);
        assert_eq!(empty.byte_cap(), 9000);
    }

    /// Words at the edges of what `mem::slab::next_threshold` computes with:
    /// 32-bit halves, the sign bit Coil compares by, and saturation.
    const THRESHOLD_EDGES: [u64; 16] = [
        0, 1, 2, 3, 4096, 1 << 20, (1 << 31) + 7, (1 << 32) - 1, 1 << 32, (1 << 32) + 1,
        1 << 62, (1 << 63) - 1, 1 << 63, u64::MAX / 3, u64::MAX / 3 + 1, u64::MAX,
    ];

    fn threshold_options(growth_factor: u64, gc_threshold: u64) -> common::MemoryOptions {
        common::MemoryOptions { growth_factor, gc_threshold, ..Default::default() }
    }

    /// The threshold after a collection, as Coil computes it, is what Rust
    /// computed under both collecting strategies, across every edge of
    /// the live bytes, the growth factor, the floor and the cap.
    #[test]
    fn the_coil_threshold_matches_the_rust_one() {
        for strategy in [common::MemoryStrategy::Counting, common::MemoryStrategy::MarkSweep] {
            let mut heap = thread_heap();
            heap.set_memory(strategy);
            let held = heap.size();
            for bytes in THRESHOLD_EDGES {
                for growth in THRESHOLD_EDGES {
                    for floor in THRESHOLD_EDGES {
                        for cap in THRESHOLD_EDGES {
                            let options = threshold_options(growth, floor);
                            let (bytes, cap) = (bytes as usize, cap as usize);
                            heap.set_threshold_inputs_for_test(bytes, options, cap);
                            assert_eq!(
                                heap.next_threshold(),
                                Heap::rust_threshold_for_test(bytes, options, cap),
                                "{strategy:?}: {bytes} bytes, growth {growth}, floor {floor}, cap {cap}",
                            );
                        }
                    }
                }
            }
            // The heap's own count again, which its drop checks.
            heap.set_threshold_inputs_for_test(held, common::MemoryOptions::default(), usize::MAX);
        }
    }

    /// The cases the formula's order decides: a product that only just
    /// fits, one that only just does not, a cap below the floor, and a
    /// growth factor below two.
    #[test]
    fn the_coil_threshold_saturates_and_clamps() {
        const MAX: usize = usize::MAX;
        let unlimited = MAX;
        // Live bytes, growth factor, floor, cap, the threshold.
        let cases: [(usize, u64, u64, usize, usize); _] = [
            // Near overflow: MAX is a multiple of 3, so the first fits.
            (MAX / 3, 3, 0, unlimited, MAX),
            (MAX / 3 + 1, 3, 0, unlimited, MAX),
            (MAX / 2, 2, 0, unlimited, MAX - 1),
            (MAX / 2 + 1, 2, 0, unlimited, MAX),
            ((1 << 32) + 1, 1 << 32, 0, unlimited, MAX),
            // Past the sign bit but within a word; then a cross term of
            // 2^32, and a low sum that carries.
            ((1 << 32) + 3, 1 << 31, 0, unlimited, (1 << 63) + (3 << 31)),
            ((1 << 33) + 1, 1 << 31, 0, unlimited, MAX),
            ((1 << 33) - 1, (1 << 31) + 1, 0, unlimited, MAX),
            (MAX, 2, 0, 1 << 40, 1 << 40),
            // The cap wins over the floor.
            (0, 0, 0, 4096, 4096),
            (100, 0, 1 << 30, 4096, 4096),
            (0, 0, 0, 0, 0),
            // The default floor, and an explicit one.
            (100, 0, 0, unlimited, 1 << 20),
            (100, 0, 5000, unlimited, 5000),
            // A growth factor of 0 (unset) or 1 grows by two.
            (1 << 21, 0, 0, unlimited, 1 << 22),
            (1 << 21, 1, 0, unlimited, 1 << 22),
            (1 << 21, 3, 0, unlimited, 3 << 21),
        ];
        for (bytes, growth, floor, cap, expected) in cases {
            let options = threshold_options(growth, floor);
            assert_eq!(Heap::rust_threshold_for_test(bytes, options, cap), expected, "the oracle: {bytes} x {growth}");
            for strategy in [common::MemoryStrategy::Counting, common::MemoryStrategy::MarkSweep] {
                let mut heap = thread_heap();
                heap.set_memory(strategy);
                let held = heap.size();
                heap.set_threshold_inputs_for_test(bytes, options, cap);
                assert_eq!(heap.next_threshold(), expected, "{strategy:?}: {bytes} x {growth}, floor {floor}, cap {cap}");
                heap.set_threshold_inputs_for_test(held, common::MemoryOptions::default(), usize::MAX);
            }
        }
    }

    #[test]
    fn bounded_cycle_trials_retain_the_frontier() {
        let mut heap = thread_heap();
        heap.register_cyclic_type(5);
        let mut kinds: Vec<Box<[u8]>> = vec![Box::new([]); common::type_kinds_index(5) + 1];
        kinds[common::type_kinds_index(5)] = Box::new([common::WORD_POINTER]);
        heap.set_class_word_kinds(std::sync::Arc::new(kinds));
        let a = cow_instance(&mut heap, vec![Value::from(0u64)]);
        let b = cow_instance(&mut heap, vec![Value::from(a.addr())]);
        let Object::Instance(gc) = a else { unreachable!() };
        gc.payload_mut().set_slot(0, Value::from(b.addr()));
        a.rc_set_count(1);
        b.rc_set_count(1);
        assert_eq!(heap.cycle_garbage(&[]).len(), 2);
        heap.options.max_depth = 1;
        assert!(heap.cycle_garbage(&[]).is_empty());
        heap.options.max_depth = 2;
        assert_eq!(heap.cycle_garbage(&[]).len(), 2);
    }

    /// A counting heap that shares objects, as a thread's does.
    fn thread_heap() -> Heap {
        let mut heap = Heap::default();
        heap.set_rc_counting(true);
        heap.set_rc_frees(true);
        heap.set_nursery(true);
        heap.publish_for_threads();
        heap
    }

    #[test]
    fn bootstrap_release_requires_both_slack_and_movement() {
        let due = |snapshot: [u64; 4]| {
            // SAFETY: a full four-word snapshot with a ten-byte slack.
            unsafe { crate::native::bootstrap::release_due(std::ptr::null(), snapshot.as_ptr() as u64, 10) }
        };
        assert_eq!(due([30, 10, 0, 0]), 0);
        assert_eq!(due([31, 10, 21, 0]), 1);
        assert_eq!(due([31, 10, 22, 19]), 0);
        assert_eq!(due([31, 10, 31, 20]), 1);
        assert_eq!(due([31, i64::MAX as u64, 0, 0]), 0);
    }

    #[test]
    fn bootstrap_cleanup_queues_each_address_once() {
        let entries = [16u64, 32, 48];
        for (len, candidate, expected) in [(0, 16, 1), (3, 16, 0), (3, 48, 0), (3, 64, 1)] {
            let span = [entries.as_ptr() as u64, len];
            // SAFETY: the prefix is within entries, and the compared
            // words are opaque queue identities.
            let add = unsafe { crate::native::bootstrap::cleanup_due(std::ptr::null(), span.as_ptr() as u64, candidate) };
            assert_eq!(add, expected);
        }
    }

    /// Allocation pressure runs the program's strategy's collector: the
    /// counting strategy's cycle collector, and none under one that
    /// collects nothing (memory strategies step 3e).
    #[test]
    fn only_a_collecting_strategy_has_cycles_due() {
        let mut heap = Heap::default();
        heap.alloc_string("pressure".to_string());
        heap.set_gc_threshold_for_test(0);
        assert!(heap.cycles_due());
        heap.set_memory(common::MemoryStrategy::NoFree);
        assert!(!heap.cycles_due());
        heap.set_memory(common::MemoryStrategy::Counting);
        assert!(heap.cycles_due());
    }

    /// A done job's heap taken over by its joiner's (#2927): the result's
    /// objects are the joiner's own where they are, counted and freed as
    /// its others, with no walk that marks them shared.
    #[test]
    fn adoption_requires_both_capabilities_no_blockers_and_a_quarter_live() {
        let mut facts = AdoptionFacts {
            shares: 1, frees: 1, xlive: 0, remote: 0, young: 0, active_bumps: 0,
            weak: 0, finalizable: 0, due: 0, pending: 0, exempt: 0, live_bytes: 16383,
        };
        assert!(!facts.eligible(65536));
        facts.live_bytes += 1;
        assert!(facts.eligible(65536));
        for field in [
            |f: &mut AdoptionFacts| f.shares = 0,
            |f: &mut AdoptionFacts| f.frees = 0,
            |f: &mut AdoptionFacts| f.xlive = 1,
            |f: &mut AdoptionFacts| f.remote = 1,
            |f: &mut AdoptionFacts| f.young = 1,
            |f: &mut AdoptionFacts| f.active_bumps = 1,
            |f: &mut AdoptionFacts| f.weak = 1,
            |f: &mut AdoptionFacts| f.finalizable = 1,
            |f: &mut AdoptionFacts| f.due = 1,
            |f: &mut AdoptionFacts| f.pending = 1,
            |f: &mut AdoptionFacts| f.exempt = 1,
        ] {
            let mut blocked = AdoptionFacts { ..facts };
            field(&mut blocked);
            assert!(!blocked.eligible(65536));
        }
        facts.live_bytes = usize::MAX as u64;
        assert!(facts.eligible(65536));
        facts.live_bytes = 0;
        assert!(facts.eligible(0));
    }

    #[test]
    fn adoption_counts_scan_only_the_previous_batch() {
        for (previous, budget, next) in [(63, 0, 70), (64, 64, 7), (79, 79, 7)] {
            let mut counts = [previous, 7u64, 123, 456, 12, 3];
            // SAFETY: six words in the same order as Heap::absorb.
            let scan = unsafe {
                crate::native::bootstrap::adoption_counts(std::ptr::null(), counts.as_mut_ptr() as u64, 64)
            };
            assert_eq!(scan, budget);
            assert_eq!(counts, [next, 7, 579, 456, 15, 3]);
        }
    }

    #[test]
    fn a_taken_over_job_heap_s_objects_are_the_joiner_s_own() {
        let mut joiner = thread_heap();
        let before = joiner.live_object_count();
        let mut job = thread_heap();
        // The job's result: an array of strings, which the job owns,
        // dense enough to be taken over.
        let n = 4000;
        let leaves: Vec<Value> = (0..n).map(|i| Value::from(job.alloc_string(format!("leaf {i}")).as_ptr() as *mut u8 as u64)).collect();
        let leaf = leaves[0];
        let (arr, _) = job.alloc(ObjArray::new(leaves).of_kind(common::WORD_POINTER), Object::Array);
        let root = Value::from(arr.addr());
        job.rc_retain(root);
        job.promote_young();
        assert!(job.adoptable());
        let live = job.live_object_count();
        let chunks = job.slab_chunk_count();
        let bytes = joiner.counts.alloc_bytes + job.counts.alloc_bytes;
        joiner.absorb(job);
        assert_eq!(joiner.counts.alloc_bytes, bytes);
        assert_eq!(joiner.adopted_chunks, chunks);
        assert!(joiner.owns_slot(root.bits()) && joiner.owns_slot(leaf.bits()));
        assert_eq!(super::super::published_owner(root.bits()), Some(joiner.heap_id()));
        assert!(joiner.slab_chunk_count() >= chunks);
        assert_eq!(joiner.live_object_count(), before + live);
        let root_obj = joiner.find_object_by_addr(root.bits()).expect("the result");
        assert!(!root_obj.is_xheap(), "not marked shared");
        assert_eq!(joiner.rc_drop(root), n + 1, "the result and its strings are freed here");
        assert_eq!(joiner.live_object_count(), before + live - n - 1);
        // The joiner allocates into what it took over.
        let again = joiner.alloc_string("again".to_string());
        assert!(joiner.owns_slot(again.as_ptr() as *mut u8 as u64));
    }

    /// A small result over mostly empty chunks is not worth taking over:
    /// it would pin a chunk per size class for as long as it lives.
    #[test]
    fn a_sparse_job_heap_is_not_taken_over() {
        let mut job = thread_heap();
        let s = job.alloc_string("alone".to_string());
        job.rc_retain(Value::from(s.as_ptr() as *mut u8 as u64));
        job.promote_young();
        assert!(!job.adoptable());
    }

    /// A job heap another heap names an object of stays the job's.
    #[test]
    fn a_job_heap_with_shared_objects_is_not_taken_over() {
        let mut job = thread_heap();
        let s = job.alloc_string("shared".to_string());
        let (o, _) = (job.find_object_by_addr(s.as_ptr() as *mut u8 as u64).unwrap(), ());
        o.set_xheap();
        job.xlive_add(1);
        assert!(!job.adoptable());
        o.clear_xheap();
        job.slab.xlive_sub();
    }

    #[test]
    fn a_push_through_the_array_slots_is_seen_by_the_array() {
        let s = array_slots();
        let mut heap = Heap::default();
        let mut arr = ObjArray::new(Vec::with_capacity(4));
        arr.push(Value::from(7i64));
        let (a, _) = heap.alloc(arr, Object::Array);
        let base = a.addr() as *mut u8;
        // SAFETY: `base` is a live array and the slots come from its layout.
        unsafe {
            assert_eq!(*base.add(s.kind_at as usize), s.kind);
            assert_eq!(*base.add(s.data_at as usize), s.words_tag);
            let len = *base.add(s.len_at as usize).cast::<usize>();
            assert!(len == 1 && len < *base.add(s.cap_at as usize).cast::<usize>());
            let ptr = *base.add(s.ptr_at as usize).cast::<*mut Value>();
            *ptr.add(len) = Value::from(8i64);
            *base.add(s.len_at as usize).cast::<usize>() = len + 1;
            *base.add(s.refs_at as usize) = 1;
        }
        let Some(Object::Array(gc)) = heap.find_object_by_addr(a.addr()) else { panic!("an array") };
        let arr = gc.as_ref();
        assert_eq!((arr.len(), arr.get(1).map(|v| v.as_int())), (2, Some(8)));
        assert!(arr.may_hold_refs());
    }

    #[test]
    fn a_byte_push_through_the_array_slots_is_seen_by_the_array() {
        let s = array_slots();
        let mut heap = Heap::default();
        let mut bytes = Vec::with_capacity(4);
        bytes.push(3u8);
        let (a, _) = heap.alloc(ObjArray::from_bytes(bytes), Object::Array);
        let base = a.addr() as *mut u8;
        // SAFETY: `base` is a live byte array and the slots come from its layout.
        unsafe {
            assert_eq!(*base.add(s.data_at as usize), s.bytes_tag);
            assert_ne!(s.bytes_tag, s.words_tag);
            let len = *base.add(s.bytes_len_at as usize).cast::<usize>();
            assert!(len == 1 && len < *base.add(s.bytes_cap_at as usize).cast::<usize>());
            let ptr = *base.add(s.bytes_ptr_at as usize).cast::<*mut u8>();
            *ptr.add(len) = 200;
            *base.add(s.bytes_len_at as usize).cast::<usize>() = len + 1;
        }
        let Some(Object::Array(gc)) = heap.find_object_by_addr(a.addr()) else { panic!("an array") };
        let arr = gc.as_ref();
        assert_eq!((arr.len(), arr.get(1).map(|v| v.as_int())), (2, Some(200)));
    }

    #[test]
    fn a_share_marks_an_unpinned_object_and_copies_a_pinned_one() {
        let mut heap = Heap::default();
        let a = cow_instance(&mut heap, vec![Value::from(1i64)]);
        assert_eq!(heap.cow_share(Value::from(a.addr())), CowShare::Marked);
        assert!(a.is_shared());
        let b = cow_instance(&mut heap, vec![Value::from(2i64)]);
        b.set_pinned(true);
        let CowShare::Copied(copy) = heap.cow_share(Value::from(b.addr())) else { panic!("a pinned object is copied") };
        assert_ne!(copy.heap_addr(), b.addr());
        assert!(!b.is_shared(), "a pinned object is never shared");
        let c = heap.find_object_by_addr(copy.heap_addr()).expect("the copy");
        assert!(!c.is_pinned() && !c.is_shared(), "the copy is the new name's own");
        assert_eq!(slot_of(&heap, copy.heap_addr(), 0).as_int(), 2);
        // Not a class instance or an array: left alone.
        let (s, _) = heap.alloc(ObjString::from("x"), Object::String);
        s.set_pinned(true);
        assert_eq!(heap.cow_share(Value::from(s.addr())), CowShare::Untouched);
    }

    #[test]
    fn a_pinned_objects_copy_copies_its_pinned_children_and_shares_the_rest() {
        let mut heap = Heap::default();
        let pinned_child = cow_instance(&mut heap, vec![Value::from(3i64)]);
        pinned_child.set_pinned(true);
        let (plain_child, _) = heap.alloc(ObjArray::new(vec![Value::from(4i64)]), Object::Array);
        let grand = cow_instance(&mut heap, vec![Value::from(9i64)]);
        grand.set_pinned(true);
        let (pinned_arr, _) = heap.alloc(ObjArray::new(vec![Value::from(grand.addr()), Value::from(grand.addr())]), Object::Array);
        pinned_arr.set_pinned(true);
        let root = cow_instance(&mut heap, vec![Value::from(pinned_child.addr()), Value::from(plain_child.addr()), Value::from(pinned_arr.addr())]);
        root.set_pinned(true);
        let CowShare::Copied(copy) = heap.cow_share(Value::from(root.addr())) else { panic!("copied") };
        let copy = copy.heap_addr();
        let c0 = slot_of(&heap, copy, 0).heap_addr();
        assert_ne!(c0, pinned_child.addr(), "a pinned child is copied for the copy");
        assert_eq!(slot_of(&heap, c0, 0).as_int(), 3);
        assert_eq!(slot_of(&heap, copy, 1).heap_addr(), plain_child.addr(), "an unpinned child is held by both");
        assert!(plain_child.is_shared());
        let arr = slot_of(&heap, copy, 2).heap_addr();
        assert_ne!(arr, pinned_arr.addr());
        let Some(Object::Array(a)) = heap.find_object_by_addr(arr) else { panic!("an array") };
        let (g0, g1) = (a.as_ref().get(0).expect("0").heap_addr(), a.as_ref().get(1).expect("1").heap_addr());
        assert_ne!(g0, grand.addr(), "pinned through a pinned array");
        assert_eq!(g0, g1, "an object held twice is copied once");
        for o in [root, pinned_child, pinned_arr, grand] {
            assert!(o.is_pinned() && !o.is_shared(), "the originals stay pinned and unshared");
        }
        // The originals still hold the originals.
        assert_eq!(slot_of(&heap, root.addr(), 0).heap_addr(), pinned_child.addr());
    }

    #[test]
    fn unique_copies_a_shared_objects_pinned_children() {
        let mut heap = Heap::default();
        // Sharing by the shared bit, as with no counts.
        heap.set_rc_counting(false);
        let pinned_child = cow_instance(&mut heap, vec![Value::from(3i64)]);
        pinned_child.set_pinned(true);
        let plain_child = cow_instance(&mut heap, vec![Value::from(4i64)]);
        let root = cow_instance(&mut heap, vec![Value::from(pinned_child.addr()), Value::from(plain_child.addr())]);
        assert_eq!(heap.cow_unique(Value::from(root.addr())), None, "not shared: written in place");
        assert_eq!(heap.cow_share(Value::from(root.addr())), CowShare::Marked);
        let copy = heap.cow_unique(Value::from(root.addr())).expect("a copy").heap_addr();
        assert_ne!(slot_of(&heap, copy, 0).heap_addr(), pinned_child.addr(), "the copy gets its own pinned child");
        assert!(!pinned_child.is_shared());
        assert_eq!(slot_of(&heap, copy, 1).heap_addr(), plain_child.addr());
        assert!(plain_child.is_shared());
    }

    #[test]
    fn lane_array_keeps_each_elements_words() {
        let mut a = ObjArray::with_lanes(2, 2, 0);
        for i in 0..5_i64 {
            a.push_lanes(&[Value::from(i), Value::from(i * 10)]);
        }
        assert_eq!((a.len(), a.lanes()), (5, 2));
        assert!(a.set_lanes(1, &[Value::from(7_i64), Value::from(70_i64)]));
        assert!(!a.set_lanes(5, &[Value::from(0_i64), Value::from(0_i64)]));
        a.insert_lanes(0, &[Value::from(-1_i64), Value::from(-10_i64)]);
        let mut out = [Value::from(0_i64); 2];
        a.remove_lanes(2, &mut out);
        assert_eq!(out.map(|v| v.as_int()), [7, 70]);
        assert!(a.pop_lanes(&mut out));
        assert_eq!(out.map(|v| v.as_int()), [4, 40]);
        let all: Vec<i64> = a.lane_words().unwrap().iter().map(|v| v.as_int()).collect();
        assert_eq!(all, [-1, -10, 0, 0, 2, 20, 3, 30]);
        assert_eq!(a.copy().get_lanes(2).unwrap()[1].as_int(), 20);
        assert!(a.words().is_none(), "no one-word view of a lane array");
    }

    #[test]
    #[should_panic(expected = "two-word elements")]
    fn lane_array_refuses_a_one_word_read() {
        let a = ObjArray::from_lanes(vec![Value::from(1_i64), Value::from(2_i64)], 2, 0);
        let _ = a.get(0);
    }

    #[test]
    fn fresh_string_table_is_empty() {
        let table: Table<u32> = Table::new();
        assert!(table.is_empty());
        assert_eq!(table.len(), 0);
    }

    #[test]
    fn vector_growth_matches_each_physical_element_layout() {
        for start in 0..=17 {
            let mut words = ObjArray::with_capacity(start);
            for _ in 0..=start {
                words.push(Value::from(7i64));
            }
            assert_eq!(words.capacity(), if start < 8 { 8 } else { 2 * start });
            for extra in [1, 4, 9, 37] {
                let mut bytes = rawbuf::with_capacity::<u8>(start);
                let mut single = rawbuf::with_capacity::<f32>(start);
                let mut wide = rawbuf::with_capacity::<Value>(start);
                bytes.resize(start, 0);
                single.resize(start, 0.0);
                wide.resize(start, Value::default());
                reserve_elements(&mut bytes, extra);
                reserve_elements(&mut single, extra);
                reserve_elements(&mut wide, extra);
                let target = (start * 2).max(start + extra);
                assert_eq!(bytes.capacity(), target.max(8));
                assert_eq!(single.capacity(), target.max(4));
                assert_eq!(wide.capacity(), target.max(4));
                assert_eq!((bytes.len(), single.len(), wide.len()), (start, start, start));
            }
        }
        let mut lanes = ObjArray::from_lanes(vec![Value::default(); 6], 3, 0);
        lanes.reserve(8);
        assert_eq!(lanes.capacity(), 10);
        assert_eq!(lanes.len(), 2);
    }

    #[test]
    fn enum_payload_inlines_upto_cap_and_spills_above() {
        assert!(EnumPayload::empty().is_inline());
        assert!(EnumPayload::one(Value::from(1i64)).is_inline());
        assert!(
            EnumPayload::two(
                Value::from(1i64),
                Value::from(2i64),
            )
            .is_inline()
        );
        let four: Vec<Value> = (0..ENUM_INLINE_ARITY as i64).map(Value::from).collect();
        assert!(EnumPayload::from_vec(four).is_inline());
        let spilled =
            EnumPayload::from_vec((0..=ENUM_INLINE_ARITY as i64).map(Value::from).collect());
        assert!(!spilled.is_inline());
        assert_eq!(spilled.len(), ENUM_INLINE_ARITY + 1);
        assert_eq!(spilled[2].as_int(), 2);
    }

    #[test]
    fn instance_slots_inlines_upto_cap_and_spills_above() {
        let one = ObjInstance::with_type_id_and_fields(1, 1);
        assert!(one.slots_are_inline());
        assert_eq!(one.slot_len(), 1);

        let two = ObjInstance::with_type_id_and_fields(1, INSTANCE_INLINE_FIELDS);
        assert!(two.slots_are_inline());
        assert_eq!(two.slot_len(), INSTANCE_INLINE_FIELDS);

        let spilled = ObjInstance::with_type_id_and_fields(1, INSTANCE_INLINE_FIELDS + 1);
        assert!(!spilled.slots_are_inline());
        assert_eq!(spilled.slot_len(), INSTANCE_INLINE_FIELDS + 1);

        let from_vec = ObjInstance::with_slots(
            2,
            vec![Value::from(1i64), Value::from(2i64)],
        );
        assert!(from_vec.slots_are_inline());
        assert_eq!(from_vec.slot(1).map(|v| v.as_int()), Some(2));
    }

    #[test]
    fn dealloc_gives_back_the_bytes_alloc_counted() {
        let mut heap = Heap::default();
        let before = heap.size();
        let long = "a string too long to sit inline in the object itself";
        let objs: Vec<Object> = [ObjString::from("hi"), ObjString::from(long)].into_iter().map(|s| heap.alloc(s, Object::String).0).collect();
        let (arr, _) = heap.alloc(ObjArray::new(vec![Value::from(1i64); 9]), Object::Array);
        assert!(heap.size() > before);
        for o in objs.into_iter().chain([arr]) {
            // SAFETY: nothing names them.
            unsafe { heap.dealloc(o) };
        }
        assert_eq!(heap.size(), before);
        assert_eq!(heap.live_object_count(), 0);
    }

    /// What native code's inline string free ([`string_free`]) tests and
    /// writes matches real young strings: an inline one and a view of a
    /// buffer pass the header test, carry the probed tags and fields, sit
    /// in the probed class and are charged the probed bytes.
    #[test]
    fn string_free_matches_young_strings() {
        let sf = string_free();
        let mut heap = Heap::default();
        heap.set_nursery(true);
        let byte = |o: Object, at: u32| unsafe { *((o.addr() + u64::from(at)) as *const u8) };
        let before = heap.size();
        let (short, _) = heap.alloc(ObjString::from("hi"), Object::String);
        assert_eq!(heap.size() - before, sf.size as usize);
        // SAFETY: a live object's header word.
        let h = unsafe { (short.addr() as *const u64).read() };
        assert_eq!(h & sf.header_mask, sf.header_want);
        assert_eq!(byte(short, sf.tag_at), sf.inline_tag);
        let class = Slab::class_of(Layout::new::<GcData<ObjString>>());
        assert_eq!(heap.slab.young_cursor(class), Some(sf.class as usize));
        // Two views of one buffer: the second appended in place.
        let first = crate::StrData::copy_of(&"x".repeat(40)).concat("y");
        let second = first.concat("z");
        let accounted = second.accounted_bytes() as u32;
        let (a, _) = heap.alloc(ObjString::from_data(first), Object::String);
        let (b, _) = heap.alloc(ObjString::from_data(second), Object::String);
        assert_eq!((byte(a, sf.tag_at), byte(b, sf.tag_at)), (sf.shared_tag, sf.shared_tag));
        let word = |o: Object, at: u32| unsafe { ((o.addr() + u64::from(at)) as *const u64).read_unaligned() };
        let buf = word(a, sf.buf_at);
        assert_eq!(word(b, sf.buf_at), buf);
        // SAFETY: the buffer both views hold.
        assert_eq!(unsafe { ((buf + u64::from(sf.refs_at)) as *const usize).read() }, 2);
        assert_eq!(unsafe { ((b.addr() + u64::from(sf.accounted_at)) as *const u32).read() }, accounted);
        for o in [short, a, b] {
            // SAFETY: nothing names them.
            unsafe { heap.dealloc(o) };
        }
        assert_eq!(heap.size(), before);
    }

    #[test]
    fn published_heap_objects_read_from_other_threads() {
        let mut owner = Heap::default();
        let early = owner.alloc_string("before publish".to_string());
        let id = owner.publish();
        assert!((1..=254).contains(&id));
        assert_eq!(owner.publish(), id, "publish is idempotent");
        // Objects in chunks mapped after publishing are found too: enough
        // strings to map more chunks than the first.
        let late: Vec<u64> = (0..5000).map(|i| owner.alloc_string(format!("late {i}")).as_ptr() as u64).collect();
        let early = early.as_ptr() as u64;
        assert_eq!(super::super::published_owner(early), Some(id));
        assert_eq!(super::super::published_owner(early + 1), None, "not a slot origin");
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let words = late.clone();
                std::thread::spawn(move || {
                    let local = Heap::default();
                    assert_eq!(super::super::published_owner(words[0]), Some(id));
                    let a = local.str_at(early).map(|s| s.as_ref().data.len());
                    let n = words.iter().filter(|&&w| matches!(local.find_object_by_addr(w), Some(Object::String(_)))).count();
                    (a, n)
                })
            })
            .collect();
        for r in readers {
            assert_eq!(r.join().unwrap(), (Some(14), late.len()));
        }
        drop(owner);
        // A dropped heap leaves the directory and gives its id back.
        assert_eq!(super::super::published_owner(early), None);
        let mut next = Heap::default();
        next.alloc_string("x".to_string());
        assert!(next.publish() >= 1);
    }

    #[test]
    fn find_object_by_addr_hit_and_miss() {
        let mut heap = Heap::default();
        let (obj, _) = heap.alloc(ObjString::from("hi"), Object::String);
        let addr = obj.addr();
        assert!(matches!(
            heap.find_object_by_addr(addr),
            Some(Object::String(_))
        ));
        assert!(heap.find_object_by_addr(addr.wrapping_add(1)).is_none());
    }

    #[test]
    fn borrowed_intern_reuses_existing_string_without_heap_growth() {
        let mut heap = Heap::default();
        let first = heap.intern("literal".to_owned());
        let size = heap.size();
        let second = heap.intern_str("literal");

        assert!(Gc::ptr_eq(first, second));
        assert_eq!(heap.size(), size);
        assert_eq!(
            heap.into_iter()
                .filter(|obj| matches!(obj, Object::String(_)))
                .count(),
            1
        );
    }

    #[test]
    fn intern_ref_registers_an_existing_string_without_copying() {
        let mut heap = Heap::default();
        let (object, string) = heap.alloc(ObjString::from("raw"), Object::String);
        let resolved = heap.intern_ref(string);
        let found = heap.intern_str("raw");

        assert_eq!(object.addr(), resolved.as_ptr() as u64);
        assert!(Gc::ptr_eq(resolved, found));
    }

    #[test]
    fn intern_ref_copies_young_exposed_and_unmarked_foreign_strings() {
        let mut heap = Heap::default();
        let mut other = Heap::default();
        let foreign = other.alloc_string("foreign".repeat(10));
        let exposed = heap.alloc_string("exposed".repeat(10));
        Object::String(exposed).set_xheap();
        heap.set_nursery(true);
        let young = heap.alloc_string("young".repeat(10));
        assert_ne!(young.header.generation.get() & GEN_YOUNG, 0);
        for candidate in [foreign, exposed, young] {
            let atom = heap.intern_ref(candidate);
            assert!(!Gc::ptr_eq(candidate, atom));
            assert!(!candidate.as_ref().interned());
            assert!(atom.as_ref().interned());
            assert!(heap.owns_slot(Object::String(atom).addr()));
            assert_eq!(atom.header.generation.get() & GEN_YOUNG, 0);
            assert!(Gc::ptr_eq(atom, heap.intern_ref(candidate)));
            assert!(Gc::ptr_eq(atom, heap.intern_str(&candidate.as_ref().data)));
        }
        Object::String(exposed).clear_xheap();
    }

    #[test]
    fn intern_shared_view_keeps_its_identity_after_concat() {
        let mut heap = Heap::default();
        let prefix = "é".repeat(30);
        let data = crate::StrData::copy_of(&prefix).concat("A");
        let source = heap.alloc(ObjString::from_data(data), Object::String).1;
        let view = heap.alloc_slice(source, 0, prefix.len()).unwrap();
        let atom = heap.intern_ref(view);
        assert!(Gc::ptr_eq(atom, view));
        let joined = atom.as_ref().data.concat("B");
        assert_eq!(&*joined, format!("{prefix}B"));
        assert_eq!(&*source.as_ref().data, format!("{prefix}A"));
        assert!(Gc::ptr_eq(heap.intern(prefix), atom));
    }

    #[test]
    fn intern_program_string_pins_existing_atoms_when_collected() {
        use common::MemoryStrategy::*;
        for strategy in [Counting, NoFree, Arena, MarkSweep] {
            let mut heap = Heap::default();
            heap.set_memory(strategy);
            let s = heap.intern("atom".to_owned());
            let obj = Object::String(s);
            let before = obj.rc_count();
            let (cached, local) = heap.intern_program_string("atom");
            assert!(local);
            assert_eq!(obj.addr(), cached.addr());
            if matches!(strategy, Counting | MarkSweep) {
                assert_eq!(obj.rc_count(), crate::COUNT_IMMORTAL);
            } else {
                assert_eq!(obj.rc_count(), before);
            }
        }
    }

    #[test]
    fn intern_published_literals_share_one_frozen_identity_across_heaps() {
        use common::MemoryStrategy::*;
        let text = "constant across published heaps and their lifetimes";
        let mut previous = None;
        for strategy in [Counting, NoFree, Arena, MarkSweep] {
            let mut heap = Heap::default();
            heap.set_memory(strategy);
            heap.publish_for_threads();
            let before = heap.size();
            let (obj, local) = heap.intern_program_string(text);
            assert!(!local);
            assert_eq!(before, heap.size());
            assert!(!heap.owns_slot(obj.addr()));
            assert!(crate::frozen::contains(obj.addr()));
            assert_eq!(obj.rc_count(), crate::COUNT_IMMORTAL);
            assert!(obj.is_shared());
            assert_eq!(previous.get_or_insert(obj.addr()), &obj.addr());
        }
    }

    #[test]
    fn alloc_enum_value_reuses_unit_singletons() {
        let mut heap = Heap::default();
        let first = heap.alloc_enum_value(3, Vec::new());
        let second = heap.alloc_enum_value(3, Vec::new());

        assert_eq!(first.raw(), second.raw());
        assert_eq!(
            heap.into_iter()
                .filter(|obj| matches!(obj, Object::Enum(_)))
                .count(),
            1
        );
    }

    /// Array elements and enum payloads are raw words (ambiguous).
    #[test]
    fn for_each_reference_marks_array_words_ambiguous() {
        let mut heap = Heap::default();
        let (s, _) = heap.alloc(ObjString::from("x"), Object::String);
        let (arr, _) = heap.alloc(
            ObjArray::new(vec![Value::from(s.addr()), Value::from(7i64)]),
            Object::Array,
        );
        let (en, _) = heap.alloc(ObjEnum::new(0, EnumPayload::one(Value::from(s.addr()))), Object::Enum);
        let mut seen = Vec::new();
        arr.for_each_reference(&heap, &mut |a, precise| seen.push((a, precise)));
        assert_eq!(seen, vec![(s.addr(), false)], "immediate 7 is not a reference");
        seen.clear();
        en.for_each_reference(&heap, &mut |a, precise| seen.push((a, precise)));
        assert_eq!(seen, vec![(s.addr(), false)]);
    }

    #[test]
    fn cstr_from_addr_string_hit_and_type_miss() {
        let mut heap = Heap::default();
        let (s_obj, _) = heap.alloc(ObjString::from("coil"), Object::String);
        let (arr_obj, _) = heap.alloc(
            ObjArray::new(vec![Value::from(1i64)]),
            Object::Array,
        );

        let ptr = heap
            .cstr_from_addr(s_obj.addr())
            .expect("string addr must intern")
            .expect("string addr must yield a cstr");
        let got = unsafe { std::ffi::CStr::from_ptr(ptr) }
            .to_str()
            .expect("utf8");
        assert_eq!(got, "coil");
        assert_eq!(heap.ffi_string_live_count(), 1);
        heap.reset_ffi_strings();
        assert_eq!(heap.ffi_string_live_count(), 0);

        assert!(
            heap.cstr_from_addr(arr_obj.addr())
                .expect("type miss is Ok")
                .is_none(),
            "non-string live addr must miss"
        );
        assert!(heap.cstr_from_addr(0).expect("null is Ok").is_none());
    }

    #[test]
    fn cstr_from_addr_rejects_embedded_nul() {
        let mut heap = Heap::default();
        let (obj, _) = heap.alloc(ObjString::from("a\0b"), Object::String);
        assert!(
            heap.cstr_from_addr(obj.addr()).is_err(),
            "embedded NUL cannot become a CString"
        );
        assert_eq!(heap.ffi_string_live_count(), 0);
    }

    #[test]
    fn update_array_elements_writes_and_truncates_excess() {
        let mut heap = Heap::default();
        let (obj, gc) = heap.alloc(
            ObjArray::new(vec![Value::from(0i64), Value::from(0i64)]),
            Object::Array,
        );
        let addr = obj.addr();
        heap.update_array_elements(addr, &[10, 20, 30]);
        assert_eq!(gc.as_ref().get(0).unwrap().as_int(), 10);
        assert_eq!(gc.as_ref().get(1).unwrap().as_int(), 20);
        assert_eq!(gc.as_ref().len(), 2);
    }

    #[test]
    fn update_array_elements_noops_missing_or_wrong_type() {
        let mut heap = Heap::default();
        let (s_obj, _) = heap.alloc(ObjString::from("x"), Object::String);
        heap.update_array_elements(s_obj.addr(), &[1]);
        heap.update_array_elements(0, &[1]);
        assert!(matches!(
            heap.find_object_by_addr(s_obj.addr()),
            Some(Object::String(_))
        ));
    }

    /// One `drop` type does not stop early freeing of other types' objects;
    /// an object of a `drop` type, or one reaching it, is left to the
    /// collector, which runs the `drop`.
    #[test]
    fn early_free_is_per_drop_type() {
        let mut heap = Heap::default();
        heap.register_finalizer_type(7);
        let keep = |_: u64| false;
        let (plain, _) = heap.alloc(ObjInstance::with_type_id_and_fields(8, 1), Object::Instance);
        assert_eq!(heap.free_early(Value::from(plain.addr()), false, false, &keep), 1);
        assert!(heap.find_object_by_addr(plain.addr()).is_none());

        let (tagged, tagged_gc) = heap.alloc(ObjEnum::new(1, EnumPayload::one(Value::from(1i64))), Object::Enum);
        tagged_gc.payload_mut().type_id = 9;
        assert_eq!(heap.free_early(Value::from(tagged.addr()), true, false, &keep), 1);

        let (dropped, _) = heap.alloc(ObjInstance::with_type_id_and_fields(7, 1), Object::Instance);
        assert_eq!(heap.free_early(Value::from(dropped.addr()), true, false, &keep), 0);
        assert!(heap.find_object_by_addr(dropped.addr()).is_some());

        // A parent reaching a `drop` object keeps both: the `drop` runs
        // later and may read what the walk would free.
        let (child, child_gc) = heap.alloc(ObjEnum::new(0, EnumPayload::one(Value::from(2i64))), Object::Enum);
        child_gc.payload_mut().type_id = 7;
        heap.note_enum_type(child, 7);
        let mut kinds: Vec<Box<[u8]>> = vec![Box::new([]); common::type_kinds_index(10) + 1];
        kinds[common::type_kinds_index(10)] = Box::new([common::WORD_POINTER]);
        heap.set_class_word_kinds(std::sync::Arc::new(kinds));
        let (parent, _) = heap.alloc(ObjInstance::with_slots(10, vec![Value::from(child.addr())]), Object::Instance);
        let mut seen = Vec::new();
        parent.for_each_reference(&heap, &mut |a, precise| seen.push((a, precise)));
        assert_eq!(seen, vec![(child.addr(), true)]);
        assert_eq!(heap.free_early(Value::from(parent.addr()), true, false, &keep), 0);
        for obj in [parent, child] {
            assert!(heap.find_object_by_addr(obj.addr()).is_some());
        }
    }

    /// A `drop` that may run at an early free is listed parent first; once
    /// it has run (the object is finalized) the free gives the object back.
    #[test]
    fn early_drops_lists_pending_drops_in_walk_order() {
        let mut heap = Heap::default();
        heap.register_finalizer_type(7);
        let keep = |_: u64| false;
        let (late, _) = heap.alloc(ObjInstance::with_type_id_and_fields(7, 1), Object::Instance);
        assert!(heap.early_drops(Value::from(late.addr()), false, &keep).is_none(), "not an early drop type");
        heap.register_early_drop_type(7);
        let drops = heap.early_drops(Value::from(late.addr()), false, &keep).expect("listed");
        assert_eq!(drops.iter().map(|o| o.addr()).collect::<Vec<_>>(), vec![late.addr()]);
        assert_eq!(heap.free_early(Value::from(late.addr()), false, false, &keep), 0, "its drop has not run");
        late.claim_finalizer();
        assert!(heap.early_drops(Value::from(late.addr()), false, &keep).is_some_and(|d| d.is_empty()));
        assert_eq!(heap.free_early(Value::from(late.addr()), false, false, &keep), 1);
    }

    /// `alloc_string` skips the intern table; `intern_ref` later resolves it
    /// to the interned copy, and its lazy hash matches the eager one.
    #[test]
    fn alloc_string_is_not_interned_until_used_as_key() {
        let mut heap = Heap::default();
        let lit = heap.intern("same".to_owned());
        let runtime = heap.alloc_string("same".to_owned());
        assert!(!Gc::ptr_eq(lit, runtime));
        assert_eq!(runtime.as_ref().hash_code(), ObjString::hash("same"));
        assert!(Gc::ptr_eq(heap.intern_ref(runtime), lit));

        let fresh = heap.alloc_string("only-runtime".to_owned());
        assert!(heap.strings.find("only-runtime", ObjString::hash("only-runtime")).is_none());
        assert!(Gc::ptr_eq(heap.intern_ref(fresh), fresh));
    }

    /// A job may write its own heap's objects, and an unchecked scope (a
    /// help-stolen job) anything; outside a job the check is off.
    #[test]
    fn owner_write_check_allows_own_objects() {
        let mut own = Heap::default();
        let mut other = Heap::default();
        own.publish();
        other.publish();
        let (_, mut mine) = own.alloc(ObjArray::new(vec![Value::from(0_i64)]), Object::Array);
        let (_, mut theirs) = other.alloc(ObjArray::new(vec![Value::from(0_i64)]), Object::Array);
        {
            let _scope = OwnerWriteScope::enter(&own);
            mine.as_mut().set(0, Value::from(1_i64));
            let _help = OwnerWriteScope::unchecked();
            theirs.as_mut().set(0, Value::from(2_i64));
        }
        theirs.as_mut().set(0, Value::from(3_i64));
        assert_eq!(mine.as_ref().get(0), Some(Value::from(1_i64)));
        assert_eq!(theirs.as_ref().get(0), Some(Value::from(3_i64)));
    }

    /// A job that writes an object another thread's heap owns (a shared
    /// value written without its copy) is caught.
    #[cfg(any(debug_assertions, feature = "rc-check"))]
    #[test]
    #[should_panic(expected = "owner write check")]
    fn owner_write_check_rejects_another_heaps_object() {
        let mut own = Heap::default();
        let mut other = Heap::default();
        own.publish();
        other.publish();
        let (_, mut theirs) = other.alloc(ObjArray::new(vec![Value::from(0_i64)]), Object::Array);
        let _scope = OwnerWriteScope::enter(&own);
        theirs.as_mut().set(0, Value::from(1_i64));
    }

    fn words(vals: &[i64]) -> Vec<Value> {
        vals.iter().map(|&v| Value::from(v)).collect()
    }

    fn ints(a: &ObjArray) -> Vec<i64> {
        a.iter().map(|v| v.as_int()).collect()
    }

    #[test]
    fn byte_stamp_packs_and_reads_back_the_same_words() {
        let mut a = ObjArray::new(words(&[0, 1, 200, 255]));
        a.set_elem_kind(common::WORD_BYTE);
        assert!(a.is_packed());
        assert_eq!(a.bytes(), Some(&[0u8, 1, 200, 255][..]));
        assert_eq!(ints(&a), vec![0, 1, 200, 255]);
        assert_eq!(a.read_indexed(2, false).map(|v| v.as_int()), Some(200));
        assert_eq!(a.read_indexed(4, false), None);
        assert_eq!(a.read_indexed(-1, false), None);
        assert!(!a.may_hold_refs(), "packed bytes never hold references");
        // The stamp is not kept as an element kind.
        assert_eq!(a.elem_kind(), common::WORD_UNKNOWN);
    }

    fn floats(a: &ObjArray) -> Vec<f64> {
        a.iter().map(|v| v.as_float()).collect()
    }

    fn doubles(vals: &[f64]) -> Vec<Value> {
        vals.iter().map(|&v| Value::from(v)).collect()
    }

    #[test]
    fn f32_stamp_packs_singles_and_reads_back_the_same_words() {
        let vals = [0.0, -0.0, 1.5, f64::from(0.1f32), f64::INFINITY, f64::from(f32::MAX)];
        let mut a = ObjArray::new(doubles(&vals));
        a.set_elem_kind(common::WORD_F32);
        assert!(a.is_singles());
        assert_eq!(a.storage_bytes(), a.capacity() * 4);
        let back: Vec<u64> = a.iter().map(|v| v.bits()).collect();
        assert_eq!(back, doubles(&vals).iter().map(|v| v.bits()).collect::<Vec<_>>());
        assert!(a.read_indexed(6, false).is_none());
        assert!(!a.may_hold_refs() && a.holds_no_refs());
        assert_eq!(a.elem_kind(), common::WORD_SCALAR);
        let nan = ObjArray::new(doubles(&[f64::NAN])).of_kind(common::WORD_F32);
        assert!(nan.is_singles() && nan.get(0).is_some_and(|v| v.as_float().is_nan()));
    }

    #[test]
    fn f32_stamp_keeps_words_when_an_element_is_not_a_single() {
        let mut a = ObjArray::new(doubles(&[1.0, 0.1]));
        a.set_elem_kind(common::WORD_F32);
        assert!(!a.is_singles());
        assert_eq!(floats(&a), vec![1.0, 0.1]);
    }

    #[test]
    fn single_stores_that_fit_stay_singles_and_others_unpack() {
        let mut a = ObjArray::from_singles(vec![0.0; 3]);
        a.set(0, Value::from(2.5));
        assert!(a.store_indexed(1, Value::from(-1.0), false));
        assert!(!a.store_indexed(3, Value::from(1.0), false));
        unsafe { a.set_unchecked(2, Value::from(0.25)) };
        a.push(Value::from(8.0));
        a.insert(0, Value::from(4.0));
        a.fill_push(Value::from(1.0), 2);
        assert!(a.is_singles());
        assert_eq!(floats(&a), vec![4.0, 2.5, -1.0, 0.25, 8.0, 1.0, 1.0]);
        assert_eq!(a.remove(0).as_float(), 4.0);
        assert_eq!(a.pop().map(|v| v.as_float()), Some(1.0));
        let copy = a.copy();
        assert!(copy.is_singles());
        assert_eq!(floats(&copy), floats(&a));
        let mut b = ObjArray::from_singles(Vec::new());
        b.extend_from(&a, 1, 3);
        assert!(b.is_singles());
        assert_eq!(floats(&b), vec![-1.0, 0.25]);
        // A double no single holds (a word from a shared generic body, say)
        // moves the storage to words, keeping every element.
        a.push(Value::from(0.1));
        assert!(!a.is_singles());
        assert_eq!(floats(&a), vec![2.5, -1.0, 0.25, 8.0, 1.0, 0.1]);
    }

    #[test]
    fn byte_stamp_keeps_words_when_an_element_does_not_fit() {
        let mut a = ObjArray::new(words(&[1, 256]));
        a.set_elem_kind(common::WORD_BYTE);
        assert!(!a.is_packed());
        assert_eq!(ints(&a), vec![1, 256]);
    }

    #[test]
    fn packed_stores_that_fit_stay_bytes() {
        let mut a = ObjArray::from_bytes(vec![0; 3]);
        a.set(0, Value::from(7i64));
        assert!(a.store_indexed(1, Value::from(true), false));
        assert!(!a.store_indexed(3, Value::from(1i64), false));
        unsafe { a.set_unchecked(2, Value::from(255i64)) };
        a.push(Value::from(9i64));
        a.insert(0, Value::from(4i64));
        assert!(a.is_packed());
        assert_eq!(ints(&a), vec![4, 7, 1, 255, 9]);
        assert_eq!(a.remove(0).as_int(), 4);
        assert_eq!(a.pop().map(|v| v.as_int()), Some(9));
        assert_eq!(ints(&a), vec![7, 1, 255]);
        assert!(a.get(1).unwrap().as_bool());
        assert!(!a.may_hold_refs());
    }

    #[test]
    fn packed_store_that_does_not_fit_unpacks_losslessly() {
        // A shared generic body may store a boxed word (a heap address):
        // the array falls back to words instead of truncating it.
        for store in 0..4 {
            let mut a = ObjArray::from_bytes(vec![1, 2, 3]);
            let big = Value::from(0x1_0000i64);
            match store {
                0 => a.set(1, big),
                1 => assert!(a.store_indexed(1, big, false)),
                2 => unsafe { a.set_unchecked(1, big) },
                _ => {
                    a.remove(1);
                    a.insert(1, big);
                }
            }
            assert!(!a.is_packed(), "store {store}");
            assert!(a.may_hold_refs(), "store {store}: the next mark rescans");
            assert_eq!(ints(&a), vec![1, 0x1_0000, 3], "store {store}");
        }
        let mut a = ObjArray::from_bytes(vec![1]);
        a.push(Value::from(-1i64));
        assert!(!a.is_packed());
        assert_eq!(ints(&a), vec![1, -1]);
    }

    #[test]
    fn packed_storage_accounts_one_byte_per_element() {
        let w = ObjArray::new(Vec::with_capacity(64));
        let b = ObjArray::from_bytes(Vec::with_capacity(64));
        assert_eq!(w.storage_bytes(), 64 * mem::size_of::<Value>());
        assert_eq!(b.storage_bytes(), 64);
        assert_eq!(b.capacity(), 64);
        assert!(b.size() < w.size());
    }

    #[test]
    fn storage_changes_are_counted_once_through_take_resize() {
        let mut a = ObjArray::new(words(&[1, 2]));
        assert_eq!(a.take_resize(), None);
        let before = a.size();
        a.set_elem_kind(common::WORD_BYTE);
        // Not counted until the heap is told: size stays what was counted.
        assert_eq!(a.size(), before);
        assert_eq!(a.take_resize(), Some((16, 2)));
        assert_eq!(a.take_resize(), None);
        a.set(0, Value::from(1000i64));
        assert_eq!(a.take_resize(), Some((2, 16)));
    }

    #[test]
    fn byte_copies_work_on_both_storages() {
        for packed in [false, true] {
            let mut a = if packed {
                ObjArray::from_bytes(vec![0; 4])
            } else {
                ObjArray::new(words(&[0, 0, 0, 0]))
            };
            a.write_bytes_at(1, &[7, 8, 9, 10]);
            assert_eq!(ints(&a), vec![0, 7, 8, 9], "packed {packed}");
            assert_eq!(a.to_byte_vec(), vec![0, 7, 8, 9], "packed {packed}");
            assert_eq!(a.is_packed(), packed);
        }
        let mut heap = Heap::default();
        let (obj, gc) = heap.alloc(ObjArray::from_bytes(vec![0; 2]), Object::Array);
        heap.update_array_bytes(obj.addr(), &[3, 4, 5]);
        assert_eq!(gc.as_ref().bytes(), Some(&[3u8, 4][..]));
    }

    #[test]
    fn packed_copy_stays_packed() {
        let a = ObjArray::from_bytes(vec![5, 6]);
        let c = a.copy();
        assert!(c.is_packed());
        assert_eq!(ints(&c), vec![5, 6]);
        assert_eq!(a.to_vec(), words(&[5, 6]));
        assert_eq!(a.slice_to_vec(1, 2), words(&[6]));
    }

    #[test]
    fn copy_keeps_the_pointer_kind() {
        let mut a = ObjArray::new(words(&[0]));
        a.set_elem_kind(common::WORD_POINTER);
        assert_eq!(a.copy().elem_kind(), common::WORD_POINTER);
        assert_eq!(ObjArray::new(words(&[0])).copy().elem_kind(), common::WORD_UNKNOWN);
    }

}

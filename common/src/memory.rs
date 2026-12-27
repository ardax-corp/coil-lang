//! The memory strategy a program is compiled for (`--memory`,
//! `docs/internals/memory-strategy.md`). The compiler reads its capabilities
//! to decide which ownership events it lowers to code; the runtime reads them
//! to decide what it keeps and frees. An archive records the strategy, so the
//! code and the runtime always agree.

/// Per-heap strategy settings. Byte quantities are target independent.
/// Zero selects the runtime default for each field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(compare(PartialEq))]
pub struct MemoryOptions {
    pub capacity: u64,
    pub gc_threshold: u64,
    pub growth_factor: u64,
    pub max_depth: u64,
}

/// A program's memory strategy. Only the built-in ones for now; the
/// `mem::Strategy` trait of plan step 2 replaces this with any registered
/// strategy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MemoryStrategy {
    /// Reference counts with compiler elision, reuse in place, early frees
    /// and the cycle collector (`docs/internals/memory.md`). The default.
    #[default]
    Counting,
    /// Nothing is counted and nothing is freed: an arena that lives as long
    /// as the program. Copy-on-write falls back to the sticky shared flag.
    /// `drop` still runs at the end of the owning scope. Experimental.
    NoFree,
    /// An arena per heap (plan step 4): objects are bump-allocated and given
    /// back with their heap. Resource objects (an instance of a class with a
    /// `drop`, a coroutine, a stream, a handle) keep counts, so a `drop`
    /// runs when the last counted owner goes (decision 4); every other
    /// object is born with the immortal count, so no count change touches
    /// it and copy-on-write keeps the sticky shared flag.
    Arena,
    /// A tracing collector (plan step 5): mark from the roots, sweep what
    /// is left. Resource objects keep counts as under the arena; every
    /// other object is born with the immortal count and the traced mark
    /// of its header, which tells the sweep it is the collector's.
    MarkSweep,
}

/// Constant results of the sealed Coil Strategy methods. This value is
/// internal to a build. Existing archives still identify a profile by code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryCapabilities {
    pub counts: bool,
    pub counts_all: bool,
    pub frees: bool,
    pub collects: bool,
    pub traces: bool,
}

impl MemoryCapabilities {
    pub const fn from_values([counts, counts_all, frees, collects, traces]: [bool; 5]) -> Self {
        Self { counts, counts_all, frees, collects, traces }
    }

    pub const fn values(self) -> [bool; 5] {
        [self.counts, self.counts_all, self.frees, self.collects, self.traces]
    }
}

impl MemoryStrategy {
    /// Every strategy, in the order of their archive codes.
    pub const ALL: [Self; 4] = [Self::Counting, Self::NoFree, Self::Arena, Self::MarkSweep];

    /// The name `--memory` takes.
    pub fn name(self) -> &'static str {
        match self {
            Self::Counting => "rc",
            Self::NoFree => "none",
            Self::Arena => "arena",
            Self::MarkSweep => "gc",
        }
    }

    /// The name `#[memory(Name)]` on `fn main` gives it.
    pub fn type_name(self) -> &'static str {
        match self {
            Self::Counting => "Counting",
            Self::NoFree => "NoFree",
            Self::Arena => "Arena",
            Self::MarkSweep => "MarkSweep",
        }
    }

    /// The strategy `#[memory(Name)]` names.
    pub fn from_type_name(s: &str) -> Result<Self, String> {
        Self::ALL.into_iter().find(|m| m.type_name() == s).ok_or_else(|| {
            let names: Vec<String> = Self::ALL.iter().map(|m| format!("`{}`", m.type_name())).collect();
            format!("unknown memory strategy `{s}` (expected {})", names.join(" or "))
        })
    }

    /// The strategy `--memory NAME` names.
    pub fn parse(s: &str) -> Result<Self, String> {
        Self::ALL.into_iter().find(|m| m.name() == s).ok_or_else(|| {
            let names: Vec<&str> = Self::ALL.iter().map(|m| m.name()).collect();
            format!("invalid --memory `{s}` (expected {})", names.join("|"))
        })
    }

    /// The byte an archive records it as.
    pub fn code(self) -> u8 {
        match self {
            Self::Counting => 0,
            Self::NoFree => 1,
            Self::Arena => 2,
            Self::MarkSweep => 3,
        }
    }

    /// The strategy an archive's byte records, `None` for one this build
    /// does not know.
    pub fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.code() == code)
    }

    // Compatibility contract for existing images. Do not derive execution
    // decisions from these predicates. The compiler checks Coil against
    // them and passes the evaluated values to lowering and the runtime.
    /// Owners are counted: the compiler inserts count operations, and an
    /// object's last owner releases it (runs its `drop`, frees it).
    pub fn counts(self) -> bool {
        matches!(self, Self::Counting | Self::Arena | Self::MarkSweep)
    }

    /// Every object is counted: the compiler reuses a dying object's slot,
    /// and copy-on-write asks the count whether a shared object has one
    /// owner left. Under a strategy that counts only some objects, the rest
    /// are born immortal ([`Self::counts`] without this).
    pub fn counts_all(self) -> bool {
        matches!(self, Self::Counting)
    }

    /// Memory is given back before the program ends: early frees free.
    pub fn frees(self) -> bool {
        matches!(self, Self::Counting)
    }

    /// A collector runs, on allocation pressure and when asked
    /// (`gc::collect`): the counting strategy's cycle collector, the
    /// tracing one's mark and sweep.
    pub fn collects(self) -> bool {
        matches!(self, Self::Counting | Self::MarkSweep)
    }

    /// Objects no count change touches are the tracing collector's: born
    /// with the traced mark of their header, and freed by its sweep.
    pub fn traces(self) -> bool {
        matches!(self, Self::MarkSweep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_codes_round_trip() {
        for m in MemoryStrategy::ALL {
            assert_eq!(MemoryStrategy::parse(m.name()), Ok(m));
            assert_eq!(MemoryStrategy::from_code(m.code()), Some(m));
        }
        assert!(MemoryStrategy::parse("marksweep").is_err());
        for m in MemoryStrategy::ALL {
            assert_eq!(MemoryStrategy::from_type_name(m.type_name()), Ok(m));
        }
        assert!(MemoryStrategy::from_type_name("rc").is_err());
        assert_eq!(MemoryStrategy::from_code(200), None);
    }
}

pub mod layout {
    //! The runtime's object header and heap layout as a strategy written in
    //! Coil reads it (`docs/internals/memory-strategy.md`, steps 3a, 3d):
    //! each const names an entry the hooks ask for with
    //! `mem::raw::layout(which)`, and the doc on it says what the entry's
    //! value is. The value is the runtime's own (`machine::layout_value`),
    //! which native code writes in as a constant when it compiles the hook,
    //! so an archive compiled by one build runs on another's layout.

    /// Byte offset of an object header's 32-bit count.
    pub const HEADER_COUNT: i64 = 0;
    /// Byte offset of an object header's flag byte.
    pub const HEADER_FLAGS: i64 = 1;
    /// The flag of an object another thread's heap may name.
    pub const FLAG_XHEAP: i64 = 2;
    /// The count of an object no count change touches.
    pub const COUNT_IMMORTAL: i64 = 3;
    /// Byte offset in a heap of its slab span's first address.
    pub const HEAP_SLAB_LO: i64 = 4;
    /// Byte offset in a heap of its slab span's end.
    pub const HEAP_SLAB_HI: i64 = 5;
    /// Byte offset in a heap of the pointer to the span it published to
    /// other threads (`[lo, hi)`).
    pub const HEAP_PUBLISHED_SPAN: i64 = 6;
    /// Byte offsets in a heap's allocation counters
    /// (`mem::counting::counters()`): the gate (non-zero while a young
    /// object may be bumped inline), the bit words of the types with a
    /// `drop` and their count, the bytes and the objects allocated.
    pub const COUNTS_GATE: i64 = 7;
    pub const COUNTS_FIN_WORDS: i64 = 8;
    pub const COUNTS_FIN_LEN: i64 = 9;
    pub const COUNTS_ALLOC_BYTES: i64 = 10;
    pub const COUNTS_LIVE: i64 = 11;
    /// Byte offsets in a nursery cursor (`mem::counting::bumps()`, one per
    /// young size class): the next free byte, the chunk's end, the list of
    /// slots freed early; the size of one; and where a freed slot links
    /// the next.
    pub const BUMP_NEXT: i64 = 12;
    pub const BUMP_END: i64 = 13;
    pub const BUMP_FREE: i64 = 14;
    pub const BUMP_BYTES: i64 = 15;
    pub const BUMP_FREE_LINK: i64 = 16;
    /// Byte offset in a heap of the pointer to its open region's cursors
    /// (one per young size class, laid out as the nursery's): what a
    /// region's code bumps (step 4c).
    pub const HEAP_REGION_BUMPS: i64 = 17;
    /// Byte offsets in a heap of its free gate (non-zero while a last
    /// owner may be freed in place) and of the flag a free sets
    /// (`docs/internals/memory-in-coil.md`, step 8).
    pub const HEAP_FREE_GATE: i64 = 18;
    pub const HEAP_FREED_EARLY: i64 = 19;
    /// The bits of an object's header word a freed slot keeps.
    pub const HEADER_KEEP: i64 = 20;
    /// A header word's bits a free in place reads (the kind, the flags of
    /// a weak target and of a shared object, the young generation) and
    /// their value for a young string no weak handle names.
    pub const STRING_HEADER_MASK: i64 = 21;
    pub const STRING_HEADER_WANT: i64 = 22;
    /// A young string: its nursery class, the bytes the heap counts for it,
    /// the byte offset and values of its storage's tag (inline bytes or a
    /// view of a shared buffer), and a view's buffer pointer, the bytes it
    /// counts and the offset of the buffer's reference count.
    pub const STRING_CLASS: i64 = 23;
    pub const STRING_SIZE: i64 = 24;
    pub const STRING_TAG_AT: i64 = 25;
    pub const STRING_INLINE_TAG: i64 = 26;
    pub const STRING_SHARED_TAG: i64 = 27;
    pub const STRING_BUF_AT: i64 = 28;
    pub const STRING_ACCOUNTED_AT: i64 = 29;
    pub const STRING_REFS_AT: i64 = 30;
    /// [`STRING_HEADER_MASK`]'s bits of a young enum no weak handle names.
    pub const ENUM_HEADER_WANT: i64 = 31;
    /// Byte offset of an enum's type (non-zero for a type with a `drop`).
    pub const ENUM_TYPE_ID_AT: i64 = 32;
    /// A product object's store (an enum's payload, an instance's
    /// fields): the offset and inline value of its tag, the offsets of
    /// its slot count, its packed word kinds and its first slot.
    pub const STORE_TAG_AT: i64 = 33;
    pub const STORE_INLINE_TAG: i64 = 34;
    pub const STORE_LEN_AT: i64 = 35;
    pub const STORE_KINDS_AT: i64 = 36;
    pub const STORE_SLOTS_AT: i64 = 37;
    /// A young enum with an inline payload: its nursery class and the
    /// bytes the heap counts for it.
    pub const ENUM_CLASS: i64 = 38;
    pub const ENUM_SIZE: i64 = 39;
    /// A plain young instance's header word under [`STRING_HEADER_MASK`].
    pub const INSTANCE_HEADER_WANT: i64 = 40;
    /// Offset of an instance's class `type_id` (`u32`).
    pub const INSTANCE_TYPE_ID_AT: i64 = 41;
    /// Nursery class index of an instance whose fields are inline.
    pub const INSTANCE_CLASS: i64 = 42;
    /// Bytes the heap accounts for such an instance.
    pub const INSTANCE_SIZE: i64 = 43;
    /// Offset in the heap of the address of its plain class table: per
    /// type index (`common::type_kinds_index`), the packed word kinds of a
    /// class whose fields' kinds are all known and that has no `drop`,
    /// else `0` (`u32` each).
    pub const HEAP_CLASS_PLAIN: i64 = 44;
    /// Offset in the heap of that table's length.
    pub const HEAP_CLASS_PLAIN_LEN: i64 = 45;
    /// `common::RECORD_TYPE_ID_BASE`.
    pub const RECORD_TYPE_BASE: i64 = 46;
    /// `common::RECORD_TYPE_ID_END`.
    pub const RECORD_TYPE_END: i64 = 47;
    /// Byte offsets in a nursery cursor of the heads of its class's lists
    /// of chunks in use (the current one first) and of spare chunks: chunk
    /// records, linked through [`CHUNK_LINK`], `0` when empty (step 9a).
    pub const BUMP_USED: i64 = 48;
    pub const BUMP_SPARE: i64 = 49;
    /// Byte offsets in a chunk's record (in its slab's table): the chunk's
    /// address, the next record of the list it is on, and (`u32`s, from
    /// the chunk's start) its first slot and the end of its last slot.
    pub const CHUNK_PTR: i64 = 50;
    pub const CHUNK_LINK: i64 = 51;
    pub const CHUNK_FIRST: i64 = 52;
    pub const CHUNK_END: i64 = 53;
    /// Table offsets and chunk record layout for mem::slab.
    pub const TABLE_SEGS: i64 = 54;
    pub const TABLE_LEN: i64 = 55;
    pub const TABLE_LO: i64 = 56;
    pub const TABLE_HI: i64 = 57;
    pub const TABLE_ROOT: i64 = 58;
    pub const CHUNK_BYTES: i64 = 59;
    pub const CHUNK_INDEX: i64 = 60;
    pub const CHUNK_SLOT_SIZE: i64 = 61;
    /// Parallel to HEAP_CLASS_PLAIN with the same length. Each u32 has
    /// the trailing field count above 16 packed kind bits, or zero to defer.
    pub const HEAP_CLASS_WIDE: i64 = 62;
    /// Spill discriminant and object-relative offsets of the two-word
    /// storage descriptor, capacity and packed kinds on native hosts.
    pub const STORE_SPILL_TAG: i64 = 63;
    pub const STORE_SPILL_PTR_AT: i64 = 64;
    pub const STORE_SPILL_LEN_AT: i64 = 65;
    pub const STORE_SPILL_CAP_AT: i64 = 66;
    pub const STORE_SPILL_KINDS_AT: i64 = 67;
    pub const WIDE_TAIL_AT: i64 = 68;
    pub const WIDE_CLASS: i64 = 69;
    pub const WIDE_SIZE: i64 = 70;
    /// Extra header flags that rule out a trailing release.
    pub const WIDE_EXCLUDED_FLAGS: i64 = 71;
    /// Byte offsets in native code's context (`machine::native::NativeCtx`)
    /// of its bail word, stack limit, trap code, unwind trace and statics,
    /// for the runtime written in Coil (docs/internals/coil-runtime-aot.md).
    pub const CTX_BAIL: i64 = 72;
    pub const CTX_STACK_LIMIT: i64 = 73;
    pub const CTX_TRAP: i64 = 74;
    pub const CTX_TRACE: i64 = 75;
    pub const CTX_STATICS: i64 = 76;
    /// The bail word of a panic that unwinds, the trap code of a helper's
    /// own panic, and the site of a frame that has none.
    pub const BAIL_PANIC: i64 = 77;
    pub const TRAP_HELPER: i64 = 78;
    pub const NO_SITE: i64 = 79;
    /// Byte offset in native code's context of its table of the program's
    /// string objects.
    pub const CTX_STRING_CACHE: i64 = 80;
    /// The runtime written in Coil (docs/internals/coil-runtime-aot.md,
    /// step 2): byte offsets in native code's context of its heap, count
    /// block, nursery cursors, the Coil runtime's own state, the collection
    /// flag and the second return word; then the object layouts its helpers
    /// build and read (an array's storage, a string's content, an enum's
    /// tag), and the number of nursery classes the inline shapes make.
    pub const CTX_HEAP: i64 = 81;
    pub const CTX_ALLOC_COUNTS: i64 = 82;
    pub const CTX_ALLOC_BUMPS: i64 = 83;
    pub const CTX_RT: i64 = 84;
    pub const CTX_GC_DUE: i64 = 85;
    pub const CTX_RET_HI: i64 = 86;
    pub const GEN_YOUNG: i64 = 87;
    pub const ARRAY_SIZE: i64 = 88;
    pub const ARRAY_DATA_AT: i64 = 89;
    pub const ARRAY_WORDS_TAG: i64 = 90;
    pub const ARRAY_PTR_AT: i64 = 91;
    pub const ARRAY_LEN_AT: i64 = 92;
    pub const ARRAY_CAP_AT: i64 = 93;
    pub const ARRAY_BYTES_TAG: i64 = 94;
    pub const ARRAY_BYTES_PTR_AT: i64 = 95;
    pub const ARRAY_BYTES_LEN_AT: i64 = 96;
    pub const ARRAY_BYTES_CAP_AT: i64 = 97;
    pub const ARRAY_SINGLES_TAG: i64 = 98;
    pub const ARRAY_SINGLES_PTR_AT: i64 = 99;
    pub const ARRAY_SINGLES_LEN_AT: i64 = 100;
    pub const ARRAY_SINGLES_CAP_AT: i64 = 101;
    pub const ARRAY_LANES_TAG: i64 = 102;
    pub const ARRAY_LANES_PTR_AT: i64 = 103;
    pub const ARRAY_LANES_LEN_AT: i64 = 104;
    pub const ARRAY_LANES_CAP_AT: i64 = 105;
    pub const ARRAY_REFS_AT: i64 = 106;
    pub const ARRAY_ELEM_KIND_AT: i64 = 107;
    pub const ARRAY_STRIDE_AT: i64 = 108;
    pub const ARRAY_TAG_MASK_AT: i64 = 109;
    pub const ARRAY_ACCOUNTED_AT: i64 = 110;
    pub const STRING_HASH_AT: i64 = 111;
    pub const STRING_INLINE_LEN_AT: i64 = 112;
    pub const STRING_INLINE_BYTES_AT: i64 = 113;
    pub const STRING_OWNED_TAG: i64 = 114;
    pub const STRING_OWNED_PTR_AT: i64 = 115;
    pub const STRING_OWNED_LEN_AT: i64 = 116;
    pub const STRING_OWNED_CAP_AT: i64 = 117;
    pub const STRING_SHARED_START_AT: i64 = 118;
    pub const STRING_SHARED_LEN_AT: i64 = 119;
    pub const STRING_SHARED_BYTES_AT: i64 = 120;
    pub const STRING_INLINE_MAX: i64 = 121;
    pub const ENUM_TAG_AT: i64 = 122;
    pub const PRODUCT_TAG: i64 = 123;
    pub const INLINE_CLASSES: i64 = 124;
    /// The header flag a value share sets (copy-on-write), and the flag of
    /// an object a name writes in place (a share copies it instead).
    pub const FLAG_SHARED: i64 = 125;
    pub const FLAG_PINNED: i64 = 126;
    /// The header flag of an object whose `drop` ran.
    pub const FLAG_FINALIZED: i64 = 127;
    /// Byte offset in native code's context of the process's hash seed,
    /// and the bit of a string's hash word that says it is cached.
    pub const CTX_HASH_SEED: i64 = 128;
    pub const STRING_HASH_SET: i64 = 129;
    /// Byte offsets in native code's context of the epoch its views check,
    /// and of the homes and mask a generator's yield hands over.
    pub const CTX_GC_EPOCH: i64 = 130;
    pub const CTX_GEN_HOMES: i64 = 131;
    pub const CTX_GEN_MASK: i64 = 132;
    /// Byte offset in a generator object of the state byte native code
    /// reads after a resume, and the value that says it is done.
    pub const CORO_STATE_AT: i64 = 133;
    pub const CORO_DONE: i64 = 134;
    /// Byte offset in native code's context of the length of its table of
    /// string objects ([`CTX_STRING_CACHE`]).
    pub const CTX_STRINGS_LEN: i64 = 135;
    /// The number of entries.
    /// The live native calls that recorded their site ([`CTX_TRACE`]'s
    /// sites, while they run): what `contract_fail` names its caller by.
    pub const CTX_CALLS: i64 = 136;
    /// The size of native code's context and of its count block, which a
    /// new thread's are made with.
    pub const CTX_BYTES: i64 = 137;
    pub const COUNTS_BYTES: i64 = 138;
    /// Byte offset in the context of the program's count of statics.
    pub const CTX_STATICS_LEN: i64 = 139;
    /// Byte offset in a lock's handle of the address of its cells, which
    /// native code reads and writes in place.
    pub const MUTEX_CELLS: i64 = 140;
    /// Byte offset in a heap's allocation counters of the cursors this
    /// thread's open region bumps (one [`BUMP_BYTES`] cursor per young
    /// size class), or 0 when it has none.
    pub const COUNTS_REGION_BUMPS: i64 = 141;
    /// Byte offset in a heap's allocation counters of the word that says
    /// the open region's end has work for each object: non-zero once one
    /// of its objects may hold an object of the heap's, is not an enum
    /// built in place, or is a weak reference's target.
    pub const COUNTS_REGION_DIRTY: i64 = 142;
    /// Byte offsets in a chunk's record of the next class head of its
    /// slab's released lists, and of its state byte (bit 0 inactive, bit 1
    /// retired), which `mem::slab::release_push` / `prepare_scan` read.
    pub const CHUNK_CLASS_LINK: i64 = 143;
    pub const CHUNK_STATE: i64 = 144;
    /// Byte offset in a chunk's record of its flag "holds an open region's
    /// objects" (`mem::slab::region_chunk`).
    pub const CHUNK_REGION: i64 = 145;
    /// Byte offset in a chunk's record of its slot size's reciprocal
    /// `ceil(2^64 / slot_size)` (`mem::slab::slot_owner`).
    pub const CHUNK_SLOT_MAGIC: i64 = 146;
    /// Byte offset in native code's context of its cache of function
    /// values native code enters with no runtime call (`fn_cache`).
    pub const CTX_FN_CACHE: i64 = 147;
    pub const ENTRIES: i64 = 148;

    /// Each entry's name in a hook's source (`LAYOUT_<name>`), by index.
    pub const NAMES: [&str; ENTRIES as usize] = [
        "HEADER_COUNT",
        "HEADER_FLAGS",
        "FLAG_XHEAP",
        "COUNT_IMMORTAL",
        "HEAP_SLAB_LO",
        "HEAP_SLAB_HI",
        "HEAP_PUBLISHED_SPAN",
        "COUNTS_GATE",
        "COUNTS_FIN_WORDS",
        "COUNTS_FIN_LEN",
        "COUNTS_ALLOC_BYTES",
        "COUNTS_LIVE",
        "BUMP_NEXT",
        "BUMP_END",
        "BUMP_FREE",
        "BUMP_BYTES",
        "BUMP_FREE_LINK",
        "HEAP_REGION_BUMPS",
        "HEAP_FREE_GATE",
        "HEAP_FREED_EARLY",
        "HEADER_KEEP",
        "STRING_HEADER_MASK",
        "STRING_HEADER_WANT",
        "STRING_CLASS",
        "STRING_SIZE",
        "STRING_TAG_AT",
        "STRING_INLINE_TAG",
        "STRING_SHARED_TAG",
        "STRING_BUF_AT",
        "STRING_ACCOUNTED_AT",
        "STRING_REFS_AT",
        "ENUM_HEADER_WANT",
        "ENUM_TYPE_ID_AT",
        "STORE_TAG_AT",
        "STORE_INLINE_TAG",
        "STORE_LEN_AT",
        "STORE_KINDS_AT",
        "STORE_SLOTS_AT",
        "ENUM_CLASS",
        "ENUM_SIZE",
        "INSTANCE_HEADER_WANT",
        "INSTANCE_TYPE_ID_AT",
        "INSTANCE_CLASS",
        "INSTANCE_SIZE",
        "HEAP_CLASS_PLAIN",
        "HEAP_CLASS_PLAIN_LEN",
        "RECORD_TYPE_BASE",
        "RECORD_TYPE_END",
        "BUMP_USED",
        "BUMP_SPARE",
        "CHUNK_PTR",
        "CHUNK_LINK",
        "CHUNK_FIRST",
        "CHUNK_END",
        "TABLE_SEGS",
        "TABLE_LEN",
        "TABLE_LO",
        "TABLE_HI",
        "TABLE_ROOT",
        "CHUNK_BYTES",
        "CHUNK_INDEX",
        "CHUNK_SLOT_SIZE",
        "HEAP_CLASS_WIDE",
        "STORE_SPILL_TAG",
        "STORE_SPILL_PTR_AT",
        "STORE_SPILL_LEN_AT",
        "STORE_SPILL_CAP_AT",
        "STORE_SPILL_KINDS_AT",
        "WIDE_TAIL_AT",
        "WIDE_CLASS",
        "WIDE_SIZE",
        "WIDE_EXCLUDED_FLAGS",
        "CTX_BAIL",
        "CTX_STACK_LIMIT",
        "CTX_TRAP",
        "CTX_TRACE",
        "CTX_STATICS",
        "BAIL_PANIC",
        "TRAP_HELPER",
        "NO_SITE",
        "CTX_STRING_CACHE",
        "CTX_HEAP",
        "CTX_ALLOC_COUNTS",
        "CTX_ALLOC_BUMPS",
        "CTX_RT",
        "CTX_GC_DUE",
        "CTX_RET_HI",
        "GEN_YOUNG",
        "ARRAY_SIZE",
        "ARRAY_DATA_AT",
        "ARRAY_WORDS_TAG",
        "ARRAY_PTR_AT",
        "ARRAY_LEN_AT",
        "ARRAY_CAP_AT",
        "ARRAY_BYTES_TAG",
        "ARRAY_BYTES_PTR_AT",
        "ARRAY_BYTES_LEN_AT",
        "ARRAY_BYTES_CAP_AT",
        "ARRAY_SINGLES_TAG",
        "ARRAY_SINGLES_PTR_AT",
        "ARRAY_SINGLES_LEN_AT",
        "ARRAY_SINGLES_CAP_AT",
        "ARRAY_LANES_TAG",
        "ARRAY_LANES_PTR_AT",
        "ARRAY_LANES_LEN_AT",
        "ARRAY_LANES_CAP_AT",
        "ARRAY_REFS_AT",
        "ARRAY_ELEM_KIND_AT",
        "ARRAY_STRIDE_AT",
        "ARRAY_TAG_MASK_AT",
        "ARRAY_ACCOUNTED_AT",
        "STRING_HASH_AT",
        "STRING_INLINE_LEN_AT",
        "STRING_INLINE_BYTES_AT",
        "STRING_OWNED_TAG",
        "STRING_OWNED_PTR_AT",
        "STRING_OWNED_LEN_AT",
        "STRING_OWNED_CAP_AT",
        "STRING_SHARED_START_AT",
        "STRING_SHARED_LEN_AT",
        "STRING_SHARED_BYTES_AT",
        "STRING_INLINE_MAX",
        "ENUM_TAG_AT",
        "PRODUCT_TAG",
        "INLINE_CLASSES",
        "FLAG_SHARED",
        "FLAG_PINNED",
        "FLAG_FINALIZED",
        "CTX_HASH_SEED",
        "STRING_HASH_SET",
        "CTX_GC_EPOCH",
        "CTX_GEN_HOMES",
        "CTX_GEN_MASK",
        "CORO_STATE_AT",
        "CORO_DONE",
        "CTX_STRINGS_LEN",
        "CTX_CALLS",
        "CTX_BYTES",
        "COUNTS_BYTES",
        "CTX_STATICS_LEN",
        "MUTEX_CELLS",
        "COUNTS_REGION_BUMPS",
        "COUNTS_REGION_DIRTY",
        "CHUNK_CLASS_LINK",
        "CHUNK_STATE",
        "CHUNK_REGION",
        "CHUNK_SLOT_MAGIC",
        "CTX_FN_CACHE",
    ];
}

/// Slab entry order is part of the strategy ABI. Keep the nursery refill
/// first (its context is the heap). Later entries may take page services.
/// Append only so older archives keep their entry ids.
#[macro_export]
macro_rules! slab_entries {
    ($consumer:ident) => {
        $consumer! {
            add_chunk, chunk_of, old_class, alloc_old, free, carve,
            stock, absorb, scan, release_pages, region_switch, spare,
            region_refill, span, next_slot, heap_id, publish, enqueue, drain,
            alloc_bytes, realloc_bytes, free_bytes, cycle_pass, cycle_seeds, root_slots, stack_words, cycle_drops, free_young, take_young, unlink_chunk, trace_pass, owned_slots, discover_roots, cleanup_step, release_action, release_edges,
            cycle_incoming, cycle_keep, release_due, cleanup_due, cycle_walk, cycle_cursor
        }
    };
}

/// The runtime written in Coil (`compiler/src/prelude/rt.coil`,
/// docs/internals/coil-runtime-aot.md): each runtime entry native code
/// calls that it implements, and the body of the embedded `coil_rt` module
/// that implements it. The body takes the call's context first, then the
/// entry's own arguments.
pub const RUNTIME_ENTRIES: &[(&str, &str)] = &[
    ("coil_native_unwind", "coil_rt::unwind"),
    ("coil_native_string", "coil_rt::string"),
    ("coil_native_alloc", "coil_rt::alloc"),
    ("coil_native_rc", "coil_rt::rc"),
    ("coil_native_collect", "coil_rt::collect"),
    ("coil_native_still", "coil_rt::still"),
    ("coil_native_free_early", "coil_rt::free_early"),
    ("coil_native_len", "coil_rt::len"),
    ("coil_native_view", "coil_rt::view"),
    ("coil_native_str_view", "coil_rt::str_view"),
    ("coil_native_enum_tag", "coil_rt::enum_tag"),
    ("coil_native_array_push", "coil_rt::push"),
    ("coil_native_array_reserve", "coil_rt::array_room"),
    ("coil_native_panic", "coil_rt::panic"),
    ("coil_native_fn_entry", "coil_rt::fn_entry"),
    ("coil_native_fn_entry_pair", "coil_rt::fn_entry_pair"),
    ("coil_native_call_value", "coil_rt::call_value"),
    ("coil_native_defer", "coil_rt::defer"),
    ("coil_native_vector", "coil_rt::vector"),
    ("coil_native_stringify", "coil_rt::stringify"),
    ("coil_native_index", "coil_rt::index"),
    ("coil_native_store_index", "coil_rt::store_index"),
    ("coil_native_set_field", "coil_rt::set_field"),
    ("coil_native_cow", "coil_rt::cow"),
    ("coil_native_cow_field", "coil_rt::cow_field"),
    ("coil_native_cow_index", "coil_rt::cow_index"),
    ("coil_native_rc_reuse", "coil_rt::rc_reuse"),
    ("coil_native_rc_take", "coil_rt::rc_take"),
    ("coil_native_offer_slot", "coil_rt::offer_slot"),
    ("coil_native_fmod", "coil_rt::float_rem"),
    ("coil_native_powf", "coil_rt::float_pow"),
    ("coil_native_ipow", "coil_rt::int_pow"),
    ("coil_native_str_eq", "coil_rt::str_eq"),
    ("coil_native_map_str_eq", "coil_rt::map_str_eq"),
    ("coil_native_lane_view", "coil_rt::lanes_view"),
    ("coil_native_lane_index", "coil_rt::lanes_index"),
    ("coil_native_lane_store", "coil_rt::lanes_store"),
    ("coil_native_lane_push", "coil_rt::lanes_push"),
    ("coil_native_lane_index_wide", "coil_rt::lanes_index_wide"),
    ("coil_native_lane_store_wide", "coil_rt::lanes_store_wide"),
    ("coil_native_lane_push_wide", "coil_rt::lanes_push_wide"),
    ("coil_native_lanes_to_words", "coil_rt::lanes_to_words"),
    ("coil_native_resume", "coil_rt::resume"),
    ("coil_native_coro_done", "coil_rt::coro_done"),
    ("coil_native_yield", "coil_rt::gen_yield"),
    ("coil_native_print", "coil_rt::print_str"),
    ("coil_native_eq", "coil_rt::eq"),
    ("coil_native_claim", "coil_rt::claim"),
    ("coil_native_ffi", "coil_rt::ffi"),
    ("coil_native_ffi_arg", "coil_rt::ffi_arg"),
    ("coil_native_ffi_done", "coil_rt::ffi_done"),
    ("coil_native_ffi_str", "coil_rt::ffi_str"),
    ("coil_native_ffi_struct_in", "coil_rt::ffi_struct_in"),
    ("coil_native_ffi_struct_out", "coil_rt::ffi_struct_out"),
    ("coil_native_cb_fn", "coil_rt::cb_fn"),
];

/// The entries a C call that may call back takes: as [`RUNTIME_ENTRIES`],
/// but only native code of a program with such a call names them.
pub const RUNTIME_CALLBACK_ENTRIES: &[(&str, &str)] = &[
    ("coil_native_cb_enter", "coil_rt::cb_enter"),
    ("coil_native_cb_leave", "coil_rt::cb_leave"),
    ("coil_native_callback", "coil_rt::callback"),
    // What an `extern fn`'s C entry calls (docs/internals/embedding.md).
    ("coil_native_export", "coil_rt::export"),
];

/// The embedding API (`coil.h`, docs/internals/embedding.md) that a
/// library on the runtime written in Coil defines for its host: each C
/// function, the body it calls and how many words that takes. A C `int`
/// argument's high half is whatever C left there. `coil_runtime_new` is
/// the backend's, which passes the program's tables to
/// [`RUNTIME_EMBED_NEW`].
pub const RUNTIME_EMBED_ENTRIES: &[(&str, &str, usize)] = &[
    ("coil_runtime_free", "coil_rt::em_free_runtime", 1),
    ("coil_runtime_panicked", "coil_rt::em_panicked", 1),
    ("coil_runtime_clear_panic", "coil_rt::em_clear_panic", 1),
    ("coil_runtime_set_heap_limit", "coil_rt::em_set_heap_limit", 2),
    ("coil_runtime_stats", "coil_rt::em_stats", 2),
    ("coil_runtime_collect", "coil_rt::em_collect", 1),
    ("coil_runtime_set_auto_collect", "coil_rt::em_set_auto_collect", 2),
    ("coil_runtime_lookup", "coil_rt::em_runtime_lookup", 2),
    ("coil_export_lookup", "coil_rt::em_lookup", 1),
    ("coil_thread_attach", "coil_rt::em_attach", 1),
    ("coil_thread_detach", "coil_rt::em_detach", 0),
    ("coil_last_error", "coil_rt::em_last_error", 0),
    ("coil_handle_release", "coil_rt::em_handle_release", 1),
    ("coil_set_buffer_allocator", "coil_rt::em_set_buffer_allocator", 4),
    ("coil_set_chunk_allocator", "coil_rt::em_set_chunk_allocator", 3),
    ("coil_set_thread_starter", "coil_rt::em_set_thread_starter", 2),
    ("coil_set_worker_threads", "coil_rt::em_set_worker_threads", 1),
    ("coil_signal_forward", "coil_rt::em_signal_forward", 1),
    ("coil_signal_deliver", "coil_rt::em_signal_deliver", 1),
    ("coil_signal_stop_status", "coil_rt::em_signal_stop_status", 0),
];

/// What the loader of host programs (`coil-load`) calls besides, on the
/// code of one program: as [`RUNTIME_EMBED_ENTRIES`], and no part of `coil.h`.
pub const RUNTIME_LOADER_ENTRIES: &[(&str, &str, usize)] = &[
    ("coil_module_init", "coil_rt::em_module_init", 2),
    ("coil_module_end", "coil_rt::em_module_end", 0),
];

/// What a debugger reads a stopped program with, on its context: as
/// [`RUNTIME_EMBED_ENTRIES`], in a program compiled with its stops.
pub const RUNTIME_DEBUG_ENTRIES: &[(&str, &str, usize)] = &[
    ("coil_debug_place", "coil_rt::dbg_place", 2),
    ("coil_debug_resumer", "coil_rt::dbg_resumer", 1),
    ("coil_debug_tasks", "coil_rt::dbg_tasks", 3),
    ("coil_debug_object", "coil_rt::object_of", 2),
    ("coil_debug_message", "coil_rt::message_of", 1),
    ("coil_debug_objects", "coil_rt::dbg_objects", 3),
];

/// The words of a task in `coil_debug_tasks`: its id, its state, what it
/// waits on and that wait's argument, and the generator it runs or waits in.
pub const DEBUG_TASK_WORDS: usize = 5;

/// The words `coil_debug_objects` fills: the live objects a count frees, the
/// ones the tracing collector frees, those nothing frees, the collections
/// run and the regions open, then per kind (its header's byte, up to
/// [`DEBUG_KINDS`]) its objects and their bytes.
pub const DEBUG_OBJECT_WORDS: usize = 5 + 2 * DEBUG_KINDS;
pub const DEBUG_KINDS: usize = 32;

/// The body `coil_runtime_new` calls.
pub const RUNTIME_EMBED_NEW: &str = "coil_rt::em_new";

/// The C allocator's functions as a library on the runtime written in Coil
/// calls them: the bodies that go through the host's byte allocator
/// (`coil_set_buffer_allocator`). Bodies whose name starts with
/// `coil_rt::clib_` and these call C's own.
pub const RUNTIME_EMBED_ALLOC: [(&str, &str); 4] = [
    ("malloc", "coil_rt::em_malloc"),
    ("calloc", "coil_rt::em_calloc"),
    ("realloc", "coil_rt::em_realloc"),
    ("free", "coil_rt::em_free"),
];

/// The same in a program that traces: the collector looks for objects in
/// the runtime's own blocks.
pub const RUNTIME_TRACE_ALLOC: [(&str, &str); 4] = [
    ("malloc", "coil_rt::gc_malloc"),
    ("calloc", "coil_rt::gc_calloc"),
    ("realloc", "coil_rt::gc_realloc"),
    ("free", "coil_rt::gc_free"),
];

/// The entry of the runtime written in Coil that runs the thread natives:
/// an executable that calls it also carries [`RUNTIME_THREAD_BODIES`].
pub const RUNTIME_THREAD_ENTRY: &str = "coil_native_host_thread";

/// The entry that runs the signal natives, whose handlers run on a thread:
/// it carries [`RUNTIME_THREAD_BODIES`] too.
pub const RUNTIME_SIGNAL_ENTRY: &str = "coil_native_host_signal";

/// The host natives the runtime written in Coil implements, by the body
/// that dispatches them: the entry native code calls in place of
/// `coil_native_host`, the body of the embedded `coil_rt` module, and the
/// natives' names. A program carries only the families it calls, and one
/// that calls a native of none is refused before it links.
pub const RUNTIME_HOST_FAMILIES: &[(&str, &str, &[&str])] = &[
    ("coil_native_host", "coil_rt::host", &[
        "stdin", "stdout", "stderr", "open", "close", "read", "write", "await_readable", "await_writable",
        "drive", "wait_ready", "from_bytes", "from_bytes_take", "to_bytes", "write_from", "hash_string", "hash_combine", "ord",
        "char", "gc_register_finalizer", "vec_with_capacity", "vec_capacity", "vec_reserve",
        "vec_clear", "vec_pop", "vec_insert", "vec_remove", "vec_from_array", "vec_extend_range", "vec_fill",
        "vec_drain", "vec_rotate_in", "vec_stamp", "clock_wall_nanos", "clock_mono_nanos", "stream_fd",
        "string_byte_at", "string_slice_bytes", "string_find_from", "string_rfind", "string_match_at",
        "string_compare", "string_keep", "string_concat", "contract_fail", "black_box", "symbol_next_id",
        "result_unit_probe", "io_capture_begin", "io_capture_end", "entropy_bytes", "ffi_f32_bits", "ffi_f32_from_bits", "ffi_take_c_string", "ffi_read_ints",
        "startup_restore", "io_wait_fd", "io_wait_handle",
    ]),
    ("coil_native_host_map", "coil_rt::host_map", &[
        "map_table", "map_find", "map_upsert", "map_probe", "map_add", "map_live", "map_len", "map_remove",
        "map_compact", "map_clear", "map_put", "map_word_mode",
    ]),
    ("coil_native_host_task", "coil_rt::host_task", &[
        "clock_sleep_ms", "coro_close", "task_scope_open", "task_scope_close", "task_scope_error",
        "task_spawn", "task_join", "task_error", "task_sleep", "task_yield", "task_next_frame", "task_cancel",
        "task_shield_enter", "task_shield_exit", "task_cond_new", "task_cond_wait", "task_cond_notify",
    ]),
    ("coil_native_host_env", "coil_rt::host_env", &[
        "env_args", "env_var", "env_set_var", "env_remove_var", "env_cwd", "env_set_cwd", "env_exit",
    ]),
    ("coil_native_host_fs", "coil_rt::host_fs", &[
        "fs_exists", "fs_is_file", "fs_is_dir", "fs_is_symlink", "fs_metadata", "fs_create_dir",
        "fs_create_dir_all", "fs_remove_file", "fs_remove_dir", "fs_remove_dir_all", "fs_rename", "fs_copy",
        "fs_read_link", "fs_symlink", "fs_list_dir", "fs_realpath",
    ]),
    ("coil_native_host_packed", "coil_rt::host_packed", &[
        "packed_dot", "packed_matmul", "packed_matrix_zip", "packed_matrix_neg", "packed_vec_arith",
    ]),
    ("coil_native_host_gc", "coil_rt::host_gc", &[
        "gc_collect", "gc_root", "gc_unroot", "gc_get", "gc_weak", "gc_upgrade", "gc_heap_bytes", "gc_region_enter",
        "gc_region_exit", "gc_set_auto_collect",
    ]),
    ("coil_native_host_mem", "coil_rt::host_mem", &[
        "mem_copy", "mem_heap", "mem_shares", "mem_count_shared", "mem_release_last", "mem_counters",
        "mem_bumps", "mem_layout", "mem_region_enter", "mem_region_exit", "mem_region_refill", "mem_os_map",
        "mem_os_unmap", "mem_os_release", "mem_os_protect", "mem_os_page_size", "mem_release_word",
        "mem_release_tree", "mem_host_available", "mem_host_alloc", "mem_host_resize", "mem_host_free",
    ]),
    ("coil_native_host_net", "coil_rt::host_net", &[
        "tcp_connect", "tcp_connect_timeout", "tcp_listen", "tcp_accept", "tcp_peer_addr", "tcp_local_addr",
        "tcp_set_nodelay", "tcp_shutdown", "udp_bind", "udp_connect", "udp_send_to", "udp_recv_from",
        "udp_local_port",
    ]),
    ("coil_native_host_tty", "coil_rt::host_tty", &[
        "tty_is_tty", "tty_size", "tty_enter_raw", "tty_leave_raw", "tty_is_raw", "tty_read_timeout",
        "tty_resized", "tty_enable_vt",
    ]),
    ("coil_native_host_process", "coil_rt::host_process", &[
        "process_spawn", "process_take_pipe", "process_wait", "process_try_wait", "process_output",
        "process_kill", "process_signal", "process_pid", "process_release",
    ]),
    (RUNTIME_SIGNAL_ENTRY, "coil_rt::host_signal", &[
        "signal_on", "signal_remove", "signal_stopping", "signal_number", "signal_disposition",
    ]),
    ("coil_native_host_realtime", "coil_rt::host_realtime", &["realtime_enter", "realtime_exit"]),
    ("coil_native_host_key_index", "coil_rt::host_key_index", &[
        "key_index_table", "key_index_probe", "key_index_insert", "key_index_remove", "key_index_compact",
        "key_index_retain", "key_index_clear", "key_index_find", "key_index_eq_mode",
    ]),
    (RUNTIME_THREAD_ENTRY, "coil_rt::host_thread", &[
        "thread_spawn", "thread_spawn_shared", "thread_join", "thread_detach", "thread_par_room",
        "thread_channel", "thread_send", "thread_send_word", "thread_recv", "thread_try_send",
        "thread_try_send_word", "thread_try_recv", "thread_close", "thread_mutex", "thread_mutex_word",
        "thread_lock", "thread_try_lock", "thread_unlock", "thread_rwlock", "thread_rwlock_word",
        "thread_freeze", "lock_acquire", "lock_release", "lock_load", "lock_store", "lock_store_word",
        "rw_acquire_read", "rw_acquire_write", "rw_try_read", "rw_try_write", "rw_release_read",
        "rw_release_write", "rw_load", "rw_store", "rw_store_word", "thread_atomic_new", "thread_atomic_load",
        "thread_atomic_store", "thread_atomic_add", "thread_atomic_swap", "thread_atomic_cas",
        "thread_buffer_new", "thread_buffer_get", "thread_buffer_set", "thread_buffer_fill",
        "thread_buffer_to_vec", "thread_buffer_copy_from",
    ]),
];

/// The entry of [`RUNTIME_HOST_FAMILIES`] that runs host native `name`.
pub fn runtime_host_entry(name: &str) -> Option<&'static str> {
    RUNTIME_HOST_FAMILIES.iter().find(|(_, _, names)| names.contains(&name)).map(|(symbol, ..)| *symbol)
}

/// Each entry of the runtime written in Coil with its body: the helpers
/// ([`RUNTIME_ENTRIES`], [`RUNTIME_CALLBACK_ENTRIES`]) and the host families.
pub fn runtime_entries() -> impl Iterator<Item = (&'static str, &'static str)> {
    RUNTIME_ENTRIES.iter().chain(RUNTIME_CALLBACK_ENTRIES).copied().chain(RUNTIME_HOST_FAMILIES.iter().map(|&(symbol, body, _)| (symbol, body)))
}

/// The panic for using a stream of another thread, reached through one of
/// its statics; the native's name and `: ` go before it.
pub const UNSENT_STREAM_PANIC: &str = "this Stream is a static of the thread that \
spawned this worker, and a file or socket stream cannot cross threads: only \
stdin(), stdout() and stderr() can be used from a static in a thread::spawn \
worker; open the stream in the worker, or send the data to the thread that \
owns it over a channel";

/// The texts the runtime written in Coil prints or puts in a panic's
/// message, each a constant `MSG_<name>` of the embedded `coil_rt` module
/// (its index here). The executable carries them as C strings.
pub const RUNTIME_TEXTS: &[(&str, &str)] = &[
    ("OUT_OF_MEMORY", "out of memory\n"),
    ("FFI_NUL", "FFI string contains an interior NUL"),
    ("FFI_CONST_BYTES", "unsupported FFI signature: ConstBytes argument must be a string or Vec<byte>"),
    ("FFI_BYTES", "unsupported FFI signature: Bytes argument must be a Vec<byte>"),
    ("FFI_SINGLES", "unsupported FFI signature: a float * argument must be a Vec<float32>"),
    ("FFI_INTS", "unsupported FFI signature: a C array of sized integers must be a Vec<int>"),
    ("FFI_STRINGS", "unsupported FFI signature: a const char ** must be a Vec<string>"),
    ("FFI_RECORDS", "unsupported FFI signature: an array of extern structs must be a Vec of its records"),
    ("FFI_RECORD", "an extern struct argument is not a record of its fields"),
    ("FFI_ELEMENT", "element "),
    ("FFI_OF_ARRAY", " of an extern struct array is not a record of its fields"),
    ("FFI_LIBRARY", "FFI library `"),
    ("FFI_NOT_LINKED", "` is not linked into this executable"),
    ("FFI_HANDLE", "invalid library handle"),
    ("FFI_SYMBOL", "FFI symbol `"),
    ("FFI_NOT_FOUND", "` not found in library"),
    ("FFI_ID", "function id out of range"),
    ("READ_INTS_LIB", "read_ints: first argument is not a dload library handle"),
    ("READ_INTS_COUNT", "read_ints: count "),
    ("READ_INTS_RANGE", " is outside 0..=1048576"),
    ("READ_INTS_NULL", "read_ints: null pointer"),
    ("CB_CLOSURE", "coil: a closure callback ran on a thread coil did not start; only a named function can run there\n"),
    ("CB_PANIC", "coil: a C callback panicked on a thread coil did not start\n"),
    ("CB_NONE", "cannot make a C callback: the function's type does not match its C signature"),
    ("DEFAULT_PATH", "/bin:/usr/bin"),
    ("PATH", "PATH"),
    ("DEV_NULL", "/dev/null"),
    ("HEAP_CAP", "heap limit exceeded: live objects outgrew the memory cap"),
    ("INSERT_AT", "Vec::insert: index "),
    ("OUT_OF_BOUNDS", " out of bounds (len "),
    ("CALLED_FROM", ", called from "),
    ("NEGATIVE_COUNT", "entropy::bytes: negative count "),
    ("NO_ENTROPY", "entropy::bytes: the OS random source failed"),
    ("NOT_A_STRING", "expected string"),
    ("EMPTY_STRING", "empty string"),
    ("NOT_ONE_CHAR", "expected single character"),
    ("CHAR_TOO_BIG", "character code out of byte range"),
    ("BYTE_TOO_BIG", "byte out of range"),
    ("RESUMED", "resumed after completion"),
    ("EARLY_SEND", "cannot send before the first yield"),
    ("BAD_HANDLE", "resumed invalid coroutine handle"),
    ("HASH_SEED", "COIL_HASH_SEED"),
    ("CANNOT_WAIT", "cannot wait for a task inside a native callback"),
    ("SCOPE_NOT_OPEN", "task scope is not open"),
    ("NOT_A_COROUTINE", "task spawn: not a coroutine"),
    ("SPAWN_OUTSIDE", "spawn outside a task scope"),
    ("SCOPE_ENDED", "spawn on a task scope that has ended"),
    ("SCOPE_OWNER", "a task scope must end in the task that opened it"),
    ("JOIN_ITSELF", "a task cannot join itself"),
    ("WORKERS", "COIL_MAX_WORKER_THREADS"),
    (
        "NOT_SENDABLE",
        "value is not sendable across threads (a closure, stream, coroutine, gc handle, partially applied function or cycle)",
    ),
    ("NOT_FROZEN", "thread::Shared::new: the value cannot be shared (NotSendable)"),
    // The natives on a stream, `close` to `await_writable` in id order.
    ("CLOSE", "close: "),
    ("READ", "read: "),
    ("WRITE", "write: "),
    ("AWAIT_READABLE", "await_readable: "),
    ("AWAIT_WRITABLE", "await_writable: "),
    ("WRITE_FROM", "write_from: "),
    ("STREAM_FD", "stream_fd: "),
    ("UNSENT", UNSENT_STREAM_PANIC),
    // What a `#[realtime]` call did (`machine::realtime`).
    ("RT_FN", "coil: realtime fn `"),
    ("RT_MADE", "allocated "),
    ("RT_FREED", "freed "),
    ("RT_GREW", "grew array storage "),
    ("RT_DID", "made "),
    ("RT_OBJECT", " object"),
    ("RT_TIME", " time"),
    ("RT_CALL", " host call"),
    ("RT_FIRST", " that may block or do IO (first: `"),
    ("RT_ONCE", " in one call (reported once)\n"),
    // The embedding API's errors (`coil_last_error`).
    ("EM_NO_RUNTIME", "a Coil function was called on a thread with no Coil runtime attached (coil_runtime_new, coil_thread_attach)"),
    ("EM_BUSY", "a Coil function was called while the runtime ran another call, from outside a C call that call made"),
    ("EM_EARLIER", "a Coil call panicked earlier; clear it with coil_runtime_clear_panic"),
    ("EM_PANICKED", "a Coil call panicked"),
    ("EM_HANDLE", "coil_handle "),
    ("EM_NOT_LIVE", " is not a live handle"),
    ("EM_STRUCT_IN", "an extern struct argument was null, or not a struct of its fields"),
    ("EM_STRUCT_OUT", "an extern fn's struct result had a null `out`, or was not a struct of its fields"),
    ("EM_NO_HANDLE", "no handle could hold the result"),
    ("EM_START", "coil_runtime_new: the system gave no memory for a runtime, or 65535 started already"),
    ("EM_ALLOC_ALL", "coil_set_buffer_allocator needs all three callbacks"),
    ("EM_ALLOC_LATE", "coil_set_buffer_allocator: allocator already in use"),
    ("EM_CHUNK_BOTH", "coil_set_chunk_allocator needs both functions"),
    ("EM_CHUNK_LATE", "coil_set_chunk_allocator: a heap chunk was already mapped, or an allocator was set"),
    ("EM_STARTER_NONE", "coil_set_thread_starter needs a function"),
    ("EM_STARTER_SET", "coil_set_thread_starter: a thread starter was set already"),
    ("EM_WORKERS_LATE", "coil_set_worker_threads: a runtime already started, or it was set"),
    ("EM_FORWARD", "coil_signal_forward: no handler may take this signal here"),
    ("EM_WORKER_NAME", "coil-reactor-"),
    ("EM_SPARE_NAME", "coil-reactor-spare"),
    ("EM_RESOLVER_NAME", "coil-resolve"),
    ("EM_CMDLINE", "/proc/self/cmdline"),
    // wasm32-wasip1 (rt.coil's wasi block).
    ("WASI_THREADS", "coil: a wait no other thread can end (no threads on wasm32-wasip1)\n"),
    ("WASI_FIBERS", "coil: no task can go on: one waits in a `defer`, a `drop` or a function C calls, and what it waits for is below it on the wasm stack\n"),
    ("WASI_DOT", "."),
    ("WASI_DEADLOCK", "task deadlock: every task is waiting on another task"),
    ("COUNT_CHECK", "coil: rc-check: live objects at the program's end with a count of 0 or past its range: "),
    ("NEWLINE_TEXT", "\n"),
    ("LEAK_OF", "coil rc-leaks: "),
    ("LEAK_OBJECTS", " objects, "),
    ("LEAK_BYTES", " bytes ("),
    ("LEAK_END", ")\n"),
    ("LEAK_STRING", "string "),
    ("LEAK_INSTANCE", "instance "),
    ("LEAK_ENUM", "enum "),
    ("LEAK_ARRAY", "array "),
    ("LEAK_FN", "function "),
    ("LEAK_CORO", "generator "),
    ("LEAK_OTHER", "other "),
    ("LEAK_COMMA", ", "),
];

/// Bodies of the embedded `coil_rt` module that an executable's generated
/// `main` calls (by entry) on the runtime written in Coil: the panic
/// report, the heap's setup, the panic's cleanup, the body a task's stack
/// starts in (whose address the runtime's state keeps), the `drop`s owed at
/// the program's end and the cycle collector (its address too, in a program
/// whose types can close a cycle).
pub const RUNTIME_BODIES: [&str; 7] = ["coil_rt::report", "coil_rt::init", "coil_rt::finish", "coil_rt::task_main", "coil_rt::shutdown", "coil_rt::cycles", "coil_rt::trace"];

/// Bodies a program that calls [`RUNTIME_THREAD_ENTRY`] also carries: a
/// worker thread's, the one that frees a thread's, channel's or lock's
/// handle (the runtime's state keeps both addresses) and the wait for the
/// threads left at the program's end.
pub const RUNTIME_THREAD_BODIES: [&str; 3] = ["coil_rt::thread_main", "coil_rt::thread_free", "coil_rt::thread_exit"];

/// Bodies whose address another body takes (`coil_rt_code_<name>`): signal
/// handlers, `atexit` hooks, the bodies of threads of the runtime's own and of
/// a host's, and what runs on a library's own stack.
pub const RUNTIME_CODE_BODIES: &[&str] = &[
    "coil_rt::sig_note", "coil_rt::sig_main", "coil_rt::tty_winch", "coil_rt::tty_signal", "coil_rt::tty_exit",
    "coil_rt::tied_exit", "coil_rt::reap_main", "coil_rt::lookup_main",
    // What the Windows console calls for its events (elsewhere nothing).
    "coil_rt::sig_ctrl",
    // A library for a host (`RUNTIME_EMBED_ENTRIES`): a call on the
    // runtime's own stack, the end of a thread that used the API, a thread
    // of the host's and the body it runs.
    "coil_rt::em_body", "coil_rt::em_leave", "coil_rt::em_thread",
    // What the strategy's hooks call for their memory natives.
    "coil_rt::st_service",
];

/// Bodies the compiler calls when it runs a program's code itself, on the
/// runtime compiled to WebAssembly (`coil-wasm`'s `coil_rt::Inside`).
pub const RUNTIME_INSIDE_BODIES: &[&str] = &[
    "coil_rt::wasi_start",
    "coil_rt::finish",
    "coil_rt::new_string",
    "coil_rt::string_len",
    "coil_rt::string_bytes",
    "coil_rt::object_of",
    "coil_rt::wasi_malloc",
    "coil_rt::wasi_free",
    "coil_rt::em_set_heap_limit",
    "coil_rt::snap_restore_at",
    "coil_rt::rc",
];

/// Whether `name` is a body of the embedded `coil_rt` module: native code
/// compiles each as a plain C function of its own (an entry's under the
/// entry's symbol), never as a program body.
pub fn is_runtime_body(name: &str) -> bool {
    name.starts_with("coil_rt::")
}

/// Coil entries the runtime only ever runs from its build-time object
/// (`machine/build.rs`): trusted host-side policy no strategy overrides
/// and no program or archive carries, so they cost a program nothing and
/// are not part of the archive format.
pub const BOOTSTRAP_HOOKS: [&str; 17] = [
    "mem::slab::root_set",
    "mem::slab::next_threshold",
    "mem::slab::count_free_slots",
    "mem::slab::prepare_scan",
    "mem::slab::filter_free_slots",
    "mem::slab::prune_nursery_chunks",
    "mem::slab::release_push",
    "mem::slab::release_take",
    "mem::slab::region_chunk",
    "mem::slab::free_rows",
    "mem::slab::chunk_register",
    "mem::slab::slot_owner",
    "mem::slab::adopt_list",
    "mem::slab::adoptable",
    "mem::slab::adoption_counts",
    "mem::slab::stock_limits",
    "mem::slab::stock_budget",
];

macro_rules! slab_names {
    ($($name:ident),*) => {
        pub const SLAB_HOOKS: [&str; 1 + [$(stringify!($name)),*].len()] =
            ["mem::slab::refill", $(concat!("mem::slab::", stringify!($name))),*];
        pub const SLAB_SYMBOLS: [&str; SLAB_HOOKS.len()] =
            ["coil_strategy_refill", $(concat!("coil_strategy_", stringify!($name))),*];
    };
}
slab_entries!(slab_names);

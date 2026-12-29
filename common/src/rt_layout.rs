//! The fixed layout of what compiled code and the runtime written in Coil
//! share: object headers, strings, arrays, products, the call context and a
//! heap's words. Every target has the same one, wasm32 too, where an
//! address still takes 8 bytes.
//!
//! The Coil side reads a number with `mem::raw::layout(which)`
//! ([`layout_value`]); the code generators read the constants. A change
//! here changes what a compiled program and its runtime agree on: both
//! come from one build of the compiler, whose identity every cache of
//! compiled code is keyed by.

use crate::memory_layout as l;

/// The value of layout entry `which` ([`crate::memory_layout`]'s indices),
/// `-1` for no entry.
#[must_use]
pub const fn layout_value(which: i64) -> i64 {
    match which {
        l::HEADER_COUNT => 4,
        l::HEADER_FLAGS => 1,
        l::FLAG_XHEAP => 64,
        l::COUNT_IMMORTAL => COUNT_IMMORTAL as i64,
        l::HEAP_SLAB_LO => 1536,
        l::HEAP_SLAB_HI => 1544,
        l::HEAP_PUBLISHED_SPAN => 35648,
        l::COUNTS_GATE => 0,
        l::COUNTS_FIN_WORDS => 8,
        l::COUNTS_FIN_LEN => 16,
        l::COUNTS_ALLOC_BYTES => 24,
        l::COUNTS_LIVE => 32,
        l::BUMP_NEXT => 0,
        l::BUMP_END => 8,
        l::BUMP_FREE => 16,
        l::BUMP_BYTES => 40,
        l::BUMP_FREE_LINK => 8,
        l::HEAP_REGION_BUMPS => 1616,
        l::HEAP_FREE_GATE => 35671,
        l::HEAP_FREED_EARLY => 35666,
        l::HEADER_KEEP => HEADER_KEEP,
        l::STRING_HEADER_MASK => HEADER_MASK,
        l::STRING_HEADER_WANT => 65537,
        l::STRING_CLASS => 1,
        l::STRING_SIZE => 64,
        l::STRING_TAG_AT => 8,
        l::STRING_INLINE_TAG => 0,
        l::STRING_SHARED_TAG => 2,
        l::STRING_BUF_AT => 16,
        l::STRING_ACCOUNTED_AT => 36,
        l::STRING_REFS_AT => 0,
        l::ENUM_HEADER_WANT => 65539,
        l::ENUM_TYPE_ID_AT => 12,
        l::STORE_TAG_AT => 16,
        l::STORE_INLINE_TAG => 0,
        l::STORE_LEN_AT => 17,
        l::STORE_KINDS_AT => 20,
        l::STORE_SLOTS_AT => 24,
        l::ENUM_CLASS => 0,
        l::ENUM_SIZE => 72,
        l::INSTANCE_HEADER_WANT => 65538,
        l::INSTANCE_TYPE_ID_AT => 8,
        l::INSTANCE_CLASS => 0,
        l::INSTANCE_SIZE => 72,
        l::HEAP_CLASS_PLAIN => 35048,
        l::HEAP_CLASS_PLAIN_LEN => 35056,
        l::RECORD_TYPE_BASE => crate::RECORD_TYPE_ID_BASE as i64,
        l::RECORD_TYPE_END => crate::RECORD_TYPE_ID_END as i64,
        l::BUMP_USED => 24,
        l::BUMP_SPARE => 32,
        l::CHUNK_PTR => 0,
        l::CHUNK_LINK => 8,
        l::CHUNK_FIRST => 32,
        l::CHUNK_END => 36,
        l::TABLE_SEGS => 40,
        l::TABLE_LEN => 296,
        l::TABLE_LO => 304,
        l::TABLE_HI => 312,
        l::TABLE_ROOT => 24,
        l::CHUNK_BYTES => 64,
        l::CHUNK_INDEX => 16,
        l::CHUNK_SLOT_SIZE => 24,
        l::HEAP_CLASS_WIDE => 35064,
        l::STORE_SPILL_TAG => 1,
        l::STORE_SPILL_PTR_AT => 24,
        l::STORE_SPILL_LEN_AT => 32,
        l::STORE_SPILL_CAP_AT => 40,
        l::STORE_SPILL_KINDS_AT => 48,
        l::WIDE_TAIL_AT => 56,
        l::WIDE_CLASS => 2,
        l::WIDE_SIZE => 136,
        l::WIDE_EXCLUDED_FLAGS => 28,
        l::CTX_BAIL => 0,
        l::CTX_STACK_LIMIT => 8,
        l::CTX_TRAP => 88,
        l::CTX_TRACE => 96,
        l::CTX_STATICS => 72,
        l::BAIL_PANIC => 2,
        l::TRAP_HELPER => 0,
        l::NO_SITE => NO_SITE as i64,
        l::CTX_STRING_CACHE => 48,
        l::CTX_HEAP => 16,
        l::CTX_ALLOC_COUNTS => 264,
        l::CTX_ALLOC_BUMPS => 272,
        l::CTX_RT => 424,
        l::CTX_GC_DUE => 232,
        l::CTX_RET_HI => 32,
        l::GEN_YOUNG => 1,
        l::ARRAY_SIZE => 64,
        l::ARRAY_DATA_AT => 8,
        l::ARRAY_WORDS_TAG => 0,
        l::ARRAY_PTR_AT => 16,
        l::ARRAY_LEN_AT => 24,
        l::ARRAY_CAP_AT => 32,
        l::ARRAY_BYTES_TAG => 1,
        l::ARRAY_BYTES_PTR_AT => 16,
        l::ARRAY_BYTES_LEN_AT => 24,
        l::ARRAY_BYTES_CAP_AT => 32,
        l::ARRAY_SINGLES_TAG => 3,
        l::ARRAY_SINGLES_PTR_AT => 16,
        l::ARRAY_SINGLES_LEN_AT => 24,
        l::ARRAY_SINGLES_CAP_AT => 32,
        l::ARRAY_LANES_TAG => 2,
        l::ARRAY_LANES_PTR_AT => 16,
        l::ARRAY_LANES_LEN_AT => 24,
        l::ARRAY_LANES_CAP_AT => 32,
        l::ARRAY_REFS_AT => 58,
        l::ARRAY_ELEM_KIND_AT => 56,
        l::ARRAY_STRIDE_AT => 57,
        l::ARRAY_TAG_MASK_AT => 40,
        l::ARRAY_ACCOUNTED_AT => 48,
        l::STRING_HASH_AT => 40,
        l::STRING_INLINE_LEN_AT => 9,
        l::STRING_INLINE_BYTES_AT => 10,
        l::STRING_OWNED_TAG => 1,
        l::STRING_OWNED_PTR_AT => 16,
        l::STRING_OWNED_LEN_AT => 32,
        l::STRING_OWNED_CAP_AT => 32,
        l::STRING_SHARED_START_AT => 24,
        l::STRING_SHARED_LEN_AT => 32,
        l::STRING_SHARED_BYTES_AT => 24,
        l::STRING_INLINE_MAX => 30,
        l::ENUM_TAG_AT => 8,
        l::PRODUCT_TAG => crate::PRODUCT_TAG as i64,
        l::INLINE_CLASSES => 3,
        l::FLAG_SHARED => 4,
        l::FLAG_PINNED => 16,
        l::FLAG_FINALIZED => 8,
        l::CTX_HASH_SEED => 416,
        l::STRING_HASH_SET => 1 << 32,
        l::CTX_GC_EPOCH => 240,
        l::CTX_GEN_HOMES => 384,
        l::CTX_GEN_MASK => 392,
        l::CORO_STATE_AT => 72,
        l::CORO_DONE => 1,
        l::CTX_STRINGS_LEN => 56,
        l::CTX_CALLS => 256,
        l::CTX_BYTES => 552,
        l::COUNTS_BYTES => 56,
        l::CTX_STATICS_LEN => 80,
        l::MUTEX_CELLS => 16,
        l::COUNTS_REGION_BUMPS => 40,
        l::COUNTS_REGION_DIRTY => 48,
        l::CHUNK_CLASS_LINK => 48,
        l::CHUNK_STATE => 56,
        l::CHUNK_REGION => 57,
        l::CHUNK_SLOT_MAGIC => 40,
        l::CTX_FAST => 400,
        l::CTX_FAST_LEN => 408,
        l::HEADER_GEN => 2,
        l::GEN_MARKED => GEN_MARKED as i64,
        l::CORO_PHASE => 12,
        l::CORO_RECORD => 16,
        l::GEN_CODE => 56,
        l::GEN_WORDS => 112,
        _ => -1,
    }
}

/// Entry `which` as an offset.
const fn at(which: i64) -> i32 {
    layout_value(which) as i32
}

// Object headers: one word, the kind byte, the flags byte, a generation
// byte, a byte the tracing collector uses, then the 32-bit count.

/// Byte offset of a header's kind byte.
pub const HEADER_KIND_OFFSET: i32 = 0;
/// Byte offset of a header's flags byte.
pub const HEADER_FLAGS_OFFSET: i32 = at(l::HEADER_FLAGS);
/// Byte offset of a header's 32-bit reference count.
pub const HEADER_COUNT_OFFSET: i32 = at(l::HEADER_COUNT);

/// A header's kinds.
pub const KIND_STRING: u8 = 1;
pub const KIND_INSTANCE: u8 = 2;
pub const KIND_ENUM: u8 = 3;
pub const KIND_ARRAY: u8 = 6;
pub const KIND_FN: u8 = 12;

/// Copy-on-write: a second place may name this object, so a write copies it
/// first. Sticky until the slot is reused.
pub const FLAG_SHARED: u8 = 1 << 2;
/// An instance's or enum's `drop` has been claimed: it never runs twice.
pub const FLAG_FINALIZED: u8 = 1 << 3;
/// Copy-on-write: a name writes this object in place without a test (an
/// alias the compiler pinned it for, `CowPin`), so a share copies it
/// instead of setting [`FLAG_SHARED`]. A pinned object is never shared.
pub const FLAG_PINNED: u8 = 1 << 4;
/// A `gc::weak` handle names this object: its release clears them.
pub const FLAG_WEAK_TARGET: u8 = 1 << 5;
/// Reachable from more than one thread's heap: every thread, its owner's
/// too, counts it atomically, and a thread that takes its last owner hands
/// it to the owning heap to free. Set before the object is reachable from
/// another heap and never cleared while it lives (B2 of
/// `docs/internals/send-sync.md`).
pub const FLAG_XHEAP: u8 = 1 << 6;

/// The generation byte of an object in a nursery chunk.
const GEN_YOUNG: u8 = 1;
/// The same byte of a counted object that lost an owner and still has one
/// (a program whose types can close a reference cycle marks it): what may
/// have left a cycle nothing outside owns. The tests of the byte
/// ([`HEADER_MASK`]) look at [`GEN_YOUNG`]'s bit alone.
pub const GEN_MARKED: u8 = GEN_YOUNG | 2;
/// Byte offset of the generation byte.
pub const HEADER_GEN_OFFSET: i32 = at(l::HEADER_GEN);

/// A count that never changes: interned and constant objects that live as
/// long as the program.
pub const COUNT_IMMORTAL: u32 = u32::MAX;

/// The header's fourth byte on an object the tracing collector frees (a
/// program of the `MarkSweep` strategy makes every object but a resource
/// one so): an immortal count without it is a constant, an interned string
/// or a frozen object, which no sweep touches.
pub const TRACED: u8 = 1;
/// Byte offset of [`TRACED`] in the header word.
pub const TRACED_BYTE: usize = 3;

/// The header word of a fresh nursery object of `kind`.
const fn young_header(kind: u8) -> u64 {
    kind as u64 | (GEN_YOUNG as u64) << 16
}

/// Header word bits a release's inline free tests: the kind, the nursery
/// bit, no weak handle, not another thread's.
const HEADER_MASK: i64 = 0xff | ((FLAG_WEAK_TARGET | FLAG_XHEAP) as i64) << 8 | (GEN_YOUNG as i64) << 16;
/// Header word bits a freed slot keeps: the finalizer's claim.
const HEADER_KEEP: i64 = (FLAG_FINALIZED as i64) << 8;

// Products: an instance's fields and an enum's payload (a tuple's items)
// are one store at one offset.

/// The most payload words an enum or tuple holds in place.
pub const ENUM_INLINE_ARITY: usize = 4;
/// The most fields an instance holds in place.
const INSTANCE_INLINE_FIELDS: usize = 4;
/// The most fields an instance holds in its own slot's tail.
const INSTANCE_WIDE_FIELDS: usize = 8;

/// Where compiled code reads a product object's slots in place, and writes
/// an instance's: byte offsets from the object's address.
#[derive(Clone, Copy, Debug)]
pub struct ProductSlots {
    /// The header's kind byte, an instance's kind and an enum's.
    pub kind_at: u32,
    pub kind: u8,
    pub enum_kind: u8,
    /// An enum's `u32` tag.
    pub enum_tag_at: u32,
    /// The storage's discriminant byte.
    pub storage_at: u32,
    /// Inline slots: the discriminant, the `u8` slot count and the words.
    pub inline_tag: u8,
    pub inline_len_at: u32,
    pub inline_slots_at: u32,
    /// Spilled slots: the discriminant and the pointer and length words.
    pub spill_tag: u8,
    pub spill_ptr_at: u32,
    pub spill_len_at: u32,
}

pub const PRODUCT_SLOTS: ProductSlots = ProductSlots {
    kind_at: HEADER_KIND_OFFSET as u32,
    kind: KIND_INSTANCE,
    enum_kind: KIND_ENUM,
    enum_tag_at: at(l::ENUM_TAG_AT) as u32,
    storage_at: at(l::STORE_TAG_AT) as u32,
    inline_tag: layout_value(l::STORE_INLINE_TAG) as u8,
    inline_len_at: at(l::STORE_LEN_AT) as u32,
    inline_slots_at: at(l::STORE_SLOTS_AT) as u32,
    spill_tag: layout_value(l::STORE_SPILL_TAG) as u8,
    spill_ptr_at: at(l::STORE_SPILL_PTR_AT) as u32,
    spill_len_at: at(l::STORE_SPILL_LEN_AT) as u32,
};

/// Where compiled code reads an array's storage in place: byte offsets from
/// the object's address.
#[derive(Clone, Copy, Debug)]
pub struct ArraySlots {
    /// The header's kind byte and an array's kind.
    pub kind_at: u32,
    pub kind: u8,
    /// The storage's discriminant byte, and word storage's.
    pub data_at: u32,
    pub words_tag: u8,
    /// Word storage's pointer, length and capacity words.
    pub ptr_at: u32,
    pub len_at: u32,
    pub cap_at: u32,
    /// Packed byte storage's discriminant and its pointer, length and
    /// capacity words.
    pub bytes_tag: u8,
    pub bytes_ptr_at: u32,
    pub bytes_len_at: u32,
    pub bytes_cap_at: u32,
    /// `f32` storage's discriminant and its pointer, length and capacity
    /// words.
    pub singles_tag: u8,
    pub singles_ptr_at: u32,
    pub singles_len_at: u32,
    pub singles_cap_at: u32,
    /// Whether an element may be an object, a `bool` byte.
    pub refs_at: u32,
}

pub const ARRAY_SLOTS: ArraySlots = ArraySlots {
    kind_at: HEADER_KIND_OFFSET as u32,
    kind: KIND_ARRAY,
    data_at: at(l::ARRAY_DATA_AT) as u32,
    words_tag: layout_value(l::ARRAY_WORDS_TAG) as u8,
    ptr_at: at(l::ARRAY_PTR_AT) as u32,
    len_at: at(l::ARRAY_LEN_AT) as u32,
    cap_at: at(l::ARRAY_CAP_AT) as u32,
    bytes_tag: layout_value(l::ARRAY_BYTES_TAG) as u8,
    bytes_ptr_at: at(l::ARRAY_BYTES_PTR_AT) as u32,
    bytes_len_at: at(l::ARRAY_BYTES_LEN_AT) as u32,
    bytes_cap_at: at(l::ARRAY_BYTES_CAP_AT) as u32,
    singles_tag: layout_value(l::ARRAY_SINGLES_TAG) as u8,
    singles_ptr_at: at(l::ARRAY_SINGLES_PTR_AT) as u32,
    singles_len_at: at(l::ARRAY_SINGLES_LEN_AT) as u32,
    singles_cap_at: at(l::ARRAY_SINGLES_CAP_AT) as u32,
    refs_at: at(l::ARRAY_REFS_AT) as u32,
};

/// An array view's state (`coil_native_view`): its words, its packed bytes
/// (a load reads the byte, a store writes it) or its `f32`s (a load widens
/// a single, a store narrows it). `0`: no view.
pub const VIEW_PLAIN: u64 = 1;
pub const VIEW_BYTES: u64 = -2i64 as u64;
pub const VIEW_SINGLES: u64 = -3i64 as u64;

/// Where compiled code reads a string in place: byte offsets from the
/// object's address.
#[derive(Clone, Copy, Debug)]
pub struct StringSlots {
    /// The header's kind byte and a string's kind.
    pub kind_at: u32,
    pub kind: u8,
    /// The hash word: `hash_set | hash` once computed, `0` before.
    pub hash_at: u32,
    pub hash_set: u64,
    /// The content's discriminant byte, and per variant where its pointer
    /// and length sit. An inline string's length is a byte and its bytes
    /// follow in the object; an owned one's pointer and length are words; a
    /// shared one is `buf + shared_bytes_at + start`, its length a `u32`.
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
}

pub const STRING_SLOTS: StringSlots = StringSlots {
    kind_at: HEADER_KIND_OFFSET as u32,
    kind: KIND_STRING,
    hash_at: at(l::STRING_HASH_AT) as u32,
    hash_set: layout_value(l::STRING_HASH_SET) as u64,
    data_tag_at: at(l::STRING_TAG_AT) as u32,
    inline_tag: layout_value(l::STRING_INLINE_TAG) as u8,
    inline_len_at: at(l::STRING_INLINE_LEN_AT) as u32,
    inline_bytes_at: at(l::STRING_INLINE_BYTES_AT) as u32,
    owned_tag: layout_value(l::STRING_OWNED_TAG) as u8,
    owned_ptr_at: at(l::STRING_OWNED_PTR_AT) as u32,
    owned_len_at: at(l::STRING_OWNED_LEN_AT) as u32,
    shared_tag: layout_value(l::STRING_SHARED_TAG) as u8,
    shared_buf_at: at(l::STRING_BUF_AT) as u32,
    shared_start_at: at(l::STRING_SHARED_START_AT) as u32,
    shared_len_at: at(l::STRING_SHARED_LEN_AT) as u32,
    shared_bytes_at: at(l::STRING_SHARED_BYTES_AT) as u32,
};

/// The longest string held inline.
pub const STRING_INLINE_MAX: usize = layout_value(l::STRING_INLINE_MAX) as usize;
/// Bytes of a string object.
const STRING_BYTES: usize = 48;

/// Byte offset of a generator's state byte, and the state of a finished one.
pub const CORO_STATE_OFFSET: i32 = at(l::CORO_STATE_AT);
pub const CORO_DONE: i64 = layout_value(l::CORO_DONE);
/// A generator object's state and its record ([`gen_record`]).
pub const CORO_PHASE_OFFSET: i32 = at(l::CORO_PHASE);
pub const CORO_RECORD_OFFSET: i32 = at(l::CORO_RECORD);

/// The values of a generator object's state (`CORO_*` in `rt.coil`).
pub mod coro_phase {
    pub const SUSPENDED: i64 = 1;
    pub const RUNNING: i64 = 2;
    pub const DONE: i64 = 3;
}

/// The record of a generator that ran (`FIBER_*` in `rt.coil`), as the code
/// of a state machine and of its resumers knows it.
pub mod gen_record {
    use super::{at, l};
    /// The code of a state machine: `code(ctx, words) -> word`; 0 for a
    /// generator with a stack of its own.
    pub const CODE: i32 = at(l::GEN_CODE);
    /// Its body's words, which that code takes.
    pub const WORDS: i32 = at(l::GEN_WORDS);
    /// Before those words: the word a resume sends, 1 when it sent none,
    /// the address and mask of the frame's counted homes, and the `yield`
    /// it waits at (0: it runs, or is done).
    pub const SEND: i32 = -40;
    pub const MISSING: i32 = -32;
    pub const HOMES: i32 = -24;
    pub const MASK: i32 = -16;
    pub const AT: i32 = -8;
}

/// Offset of the cells' address in a lock object.
pub const MUTEX_CELLS: i32 = at(l::MUTEX_CELLS);

// The call context: 8 bytes a field.

/// Non-zero once a call stopped ([`BAIL_PANIC`]).
pub const NATIVE_CTX_BAIL: i32 = at(l::CTX_BAIL);
/// Compiled code traps when its stack pointer drops below this address.
pub const NATIVE_CTX_STACK_LIMIT: i32 = at(l::CTX_STACK_LIMIT);
/// The thread's heap (the `HEAP_*` offsets).
pub const NATIVE_CTX_HEAP: i32 = at(l::CTX_HEAP);
/// The second word of a two-word result.
pub const NATIVE_CTX_RET_HI: i32 = at(l::CTX_RET_HI);
/// The program's string objects, by constant index, and how many.
pub const NATIVE_CTX_STRING_CACHE: i32 = at(l::CTX_STRING_CACHE);
pub const NATIVE_CTX_STRINGS_LEN: i32 = at(l::CTX_STRINGS_LEN);
/// Non-zero when the program has `drop`s.
pub const NATIVE_CTX_HAS_FINALIZERS: i32 = 64;
/// The module statics and how many.
pub const NATIVE_CTX_STATICS: i32 = at(l::CTX_STATICS);
pub const NATIVE_CTX_STATICS_LEN: i32 = at(l::CTX_STATICS_LEN);
/// The panic's trace: its sites, innermost first.
pub const NATIVE_CTX_TRACE: i32 = at(l::CTX_TRACE);
/// The trap a helper stopped the call with (`TRAP_*`).
pub const NATIVE_CTX_TRAP: i32 = at(l::CTX_TRAP);
/// Host calls the call made.
pub const NATIVE_CTX_HOST_CALLS: i32 = 224;
/// Non-zero when a collection is due at the next safepoint.
pub const NATIVE_CTX_GC_DUE: i32 = at(l::CTX_GC_DUE);
/// Bumped by every point where a collection may have run: compiled code
/// then reloads its rooted words.
pub const NATIVE_CTX_GC_EPOCH: i32 = at(l::CTX_GC_EPOCH);
/// The chain of `[next, site]` records of the frames that are in a call,
/// innermost first.
pub const NATIVE_CTX_CALLS: i32 = at(l::CTX_CALLS);
/// The heap's counters (`COUNTS_*`) and nursery cursors (`BUMP_*`).
pub const NATIVE_CTX_ALLOC_COUNTS: i32 = at(l::CTX_ALLOC_COUNTS);
pub const NATIVE_CTX_ALLOC_BUMPS: i32 = at(l::CTX_ALLOC_BUMPS);
/// What compiled wasm code's parking reads and writes: set when the call
/// is to park instead of unwinding, what a parked call left, the parked
/// call this one goes on with, and the word and the way it goes on
/// (`RESUME_*`).
pub const NATIVE_CTX_PARK: i32 = 312;
pub const NATIVE_CTX_PARKED: i32 = 336;
pub const NATIVE_CTX_RESUME: i32 = 352;
pub const NATIVE_CTX_RESUME_WORD: i32 = 360;
pub const NATIVE_CTX_RESUME_HOW: i32 = 368;
/// A generator body about to yield names its frame's homes here, and in the
/// mask the ones that own a count (`0`: unknown, so the cycle collector
/// keeps the generator; [`GEN_FRAME_EMPTY`] when it has no homes).
pub const NATIVE_CTX_GEN_HOMES: i32 = at(l::CTX_GEN_HOMES);
pub const NATIVE_CTX_GEN_MASK: i32 = at(l::CTX_GEN_MASK);
/// The code a function value may be entered at with no call of the runtime,
/// by body, and how many.
pub const NATIVE_CTX_FAST: i32 = at(l::CTX_FAST);
pub const NATIVE_CTX_FAST_LEN: i32 = at(l::CTX_FAST_LEN);
/// The process's hash seed.
pub const NATIVE_CTX_HASH_SEED: i32 = at(l::CTX_HASH_SEED);
/// The runtime's own state.
pub const NATIVE_CTX_RT: i32 = at(l::CTX_RT);
/// The words a local generator yields beside its yield's own word.
pub const NATIVE_CTX_YIELD_MORE: i32 = 432;
/// Bytes of a context.
pub const NATIVE_CTX_BYTES: usize = layout_value(l::CTX_BYTES) as usize;

const _: () = assert!(NATIVE_CTX_YIELD_MORE as usize + 8 * crate::YIELD_MORE_WORDS == NATIVE_CTX_BYTES);
const _: () = assert!(NATIVE_CTX_FAST_LEN as usize + 8 == NATIVE_CTX_HASH_SEED as usize);

/// [`NATIVE_CTX_GEN_HOMES`] of a frame with no homes.
pub const GEN_FRAME_EMPTY: u64 = 8;

/// The words the runtime's function entry writes at most: a function
/// value's captures, which the body takes before its arguments.
pub const FN_ENTRY_WORDS: usize = 16;
/// Where a word of [`NATIVE_CTX_FAST`]'s table keeps a body's arity.
pub const FAST_ARITY_SHIFT: u32 = 56;
/// A function value's object as `rt.coil` lays it out (`FN_ENTRY` and the
/// consts after it there): the arguments its code takes, plus 1 (0: it has
/// none; [`FN_DIRECT_PAIR`]: the code returns two words;
/// [`FN_DIRECT_DICTS`]: it takes dictionaries too), that code (#3723), and its captures and filled parameters, which are in the object while
/// they are at most [`FN_INLINE_WORDS`].
pub const FN_DIRECT_OFFSET: i32 = 14;
pub const FN_DIRECT_PAIR: u16 = 1 << 15;
pub const FN_DIRECT_DICTS: u16 = 1 << 14;
pub const FN_CODE_OFFSET: i32 = 32;
pub const FN_WORDS_OFFSET: i32 = 40;
pub const FN_INLINE_WORDS: usize = 27;

/// How a parked call goes on: with a value, trying its op again, or
/// closing.
pub const RESUME_VALUE: u64 = 1;
pub const RESUME_RETRY: u64 = 2;
pub const RESUME_CLOSE: u64 = 3;

/// Words of a park record before its frame's words, and the one that holds
/// where the frame parked.
pub const PARK_HEAD: usize = 6;
pub const PARK_SITE: usize = 2;

// Tags of a call record's site word.

/// A direct wait whose frame names its homes.
pub const ACTIVE_HOMES_TAG: u64 = 0x484f_4d45_0000_0000;
/// A wait's operands are at the record, a helper's or a caller's.
pub const WAIT_SITE_TAG: u64 = 0x5741_4954_0000_0000;
pub const WAIT_HELPER_TAG: u64 = 0x5741_4948_0000_0000;
pub const WAIT_CALLER_TAG: u64 = 0x5741_4943_0000_0000;

// A heap's words.

/// The span `[lo, hi)` every object of the heap lies in.
pub const HEAP_SLAB_LO_OFFSET: i32 = at(l::HEAP_SLAB_LO);
pub const HEAP_SLAB_HI_OFFSET: i32 = at(l::HEAP_SLAB_HI);
/// The pointer to the span the heap published to other threads.
pub const HEAP_PUBLISHED_SPAN_OFFSET: i32 = at(l::HEAP_PUBLISHED_SPAN);
/// The shared unit variants: one of `tag` below [`UNIT_ENUM_FAST`] at
/// `8 * tag` past it, `0` until it is made.
pub const HEAP_UNIT_ENUMS_OFFSET: i32 = 35136;
pub const UNIT_ENUM_FAST: usize = 64;
/// The plain class table's address, the wide one's, and their length.
pub const HEAP_CLASS_TABLES: [i32; 3] = [at(l::HEAP_CLASS_PLAIN), at(l::HEAP_CLASS_WIDE), at(l::HEAP_CLASS_PLAIN_LEN)];
/// Bytes of a heap.
pub const HEAP_BYTES: usize = 35672;

/// The allocation counters: the gate of inline allocation, the finalizer
/// table's words and length, the bytes and the objects.
pub const COUNTS_INLINE_GATE: i32 = at(l::COUNTS_GATE);
pub const COUNTS_FIN_WORDS: i32 = at(l::COUNTS_FIN_WORDS);
pub const COUNTS_FIN_LEN: i32 = at(l::COUNTS_FIN_LEN);
pub const COUNTS_ALLOC_BYTES: i32 = at(l::COUNTS_ALLOC_BYTES);
pub const COUNTS_LIVE_COUNT: i32 = at(l::COUNTS_LIVE);
pub const COUNTS_BYTES: usize = layout_value(l::COUNTS_BYTES) as usize;

/// A size class's nursery cursor: the next slot, the chunk's end, the list
/// of freed slots, and where a freed slot links to the next.
pub const BUMP_NEXT: i32 = at(l::BUMP_NEXT);
pub const BUMP_END: i32 = at(l::BUMP_END);
pub const BUMP_FREE: i32 = at(l::BUMP_FREE);
pub const BUMP_FREE_LINK: i32 = at(l::BUMP_FREE_LINK);
pub const BUMP_BYTES: i32 = at(l::BUMP_BYTES);

/// The slot size of each nursery class the inline shapes make, by cursor
/// index: the classes a new heap makes first.
pub const INLINE_CLASS_SLOTS: [u32; 3] = [56, 48, 120];
const _: () = assert!(INLINE_CLASS_SLOTS.len() as i64 == layout_value(l::INLINE_CLASSES));

/// Bytes a heap accounts for a slot held for reuse.
pub const HELD_SLOT_BYTES: usize = layout_value(l::INSTANCE_SIZE) as usize;

// Why a call stops.

/// [`NATIVE_CTX_BAIL`] of a call that unwinds.
pub const BAIL_PANIC: u64 = layout_value(l::BAIL_PANIC) as u64;

/// A helper stopped the call: the code is in [`NATIVE_CTX_TRAP`].
pub const TRAP_HELPER: u64 = 0;
pub const TRAP_OVERFLOW: u64 = 1;
pub const TRAP_DIV_ZERO: u64 = 2;
pub const TRAP_NEGATIVE_EXPONENT: u64 = 3;
pub const TRAP_SHIFT: u64 = 4;
pub const TRAP_OUT_OF_BOUNDS: u64 = 5;
pub const TRAP_STACK: u64 = 6;
/// A panic with a message the runtime made.
pub const TRAP_MESSAGE: u64 = 7;
/// An explicit `panic(msg)`.
pub const TRAP_EXPLICIT: u64 = 9;
/// Not a panic: a generator's close unwinds its body from the yield it is
/// suspended at, running its armed `defer`s.
pub const TRAP_CLOSE: u64 = 11;
/// The step budget ran out, or the heap outgrew its cap.
pub const TRAP_BUDGET: u64 = 12;
/// No site: a frame that adds nothing to the panic's trace.
pub const NO_SITE: u64 = u32::MAX as u64;

/// The message of trap `code`, when it has one of its own (not a
/// [`TRAP_MESSAGE`] or [`TRAP_EXPLICIT`] panic's text).
#[must_use]
pub fn trap_message(code: u64) -> Option<&'static str> {
    use crate::int_arith::IntTrap;
    match code {
        TRAP_MESSAGE | TRAP_EXPLICIT => None,
        TRAP_OVERFLOW => Some(IntTrap::Overflow.message()),
        TRAP_DIV_ZERO => Some(IntTrap::DivByZero.message()),
        TRAP_NEGATIVE_EXPONENT => Some(IntTrap::NegativeExponent.message()),
        TRAP_SHIFT => Some(IntTrap::ShiftOutOfRange.message()),
        TRAP_OUT_OF_BOUNDS => Some("index out of bounds"),
        TRAP_STACK => Some("stack overflow: recursion exceeds the stack limit"),
        _ => Some("native code reached an operation it does not model"),
    }
}

/// An op compiled code may panic at: the function it is in (by body id) and
/// the op's source location. A panic's trace names one per frame.
#[derive(Clone, Copy, Debug)]
pub struct NativeSite {
    pub body_id: u32,
    pub loc: crate::DebugLoc,
}

/// An enum's tag read of a word that is none.
pub const NOT_AN_ENUM: u64 = u64::MAX;

/// Set in a wide lane helper's `k` argument when the element's shape is
/// not a flat tuple of numbers: its three words wait after the element's in
/// the buffer (a `LaneIndex`'s at the start of `out`, read before the
/// element is written there).
pub const WIDE_SHAPED: u64 = 0x100;

/// A wide lane helper's `k` argument for an element of `k` words of shape
/// `[tag_mask, nest_lo, nest_hi]`: the shape written to `buf` at `at` and
/// [`WIDE_SHAPED`] set when it is not a flat tuple of numbers'.
pub fn wide_lane_k(k: usize, tag_mask: u64, nest_lo: u64, nest_hi: u64, buf: &mut [u64], at: usize) -> u64 {
    if tag_mask == 0 && nest_lo == 0 && nest_hi == 0 {
        return k as u64;
    }
    buf[at..at + 3].copy_from_slice(&[tag_mask, nest_lo, nest_hi]);
    k as u64 | WIDE_SHAPED
}

/// The integer operations compiled wasm code asks the runtime for.
pub const WASM_INT_MUL: u64 = 0;
pub const WASM_INT_DIV: u64 = 1;
pub const WASM_INT_REM: u64 = 2;
pub const WASM_INT_SHL: u64 = 3;
pub const WASM_INT_SHR: u64 = 4;
pub const WASM_INT_POW: u64 = 5;

// The C form an `extern` call's word takes.

pub const FFI_ARG_CSTR: u64 = 0;
pub const FFI_ARG_CONST_BYTES: u64 = 1;
pub const FFI_ARG_BYTES: u64 = 2;
pub const FFI_ARG_PTR: u64 = 3;
pub const FFI_ARG_FLOATS32: u64 = 4;
/// A `Vec<S>` of an `extern struct` as a packed C array `S *` (#3271): the
/// struct's id in bits 16 to 31 of the kind, its C size from bit 32
/// ([`ffi_arg_structs`]).
pub const FFI_ARG_STRUCTS: u64 = 5;
/// A `Vec` of a sized integer type as a packed C array (#3272): the element
/// tag, with `ffi::INTS_CONST` for a `readonly` one, in bits 16 to 31 of
/// the kind.
pub const FFI_ARG_INTS: u64 = 6;
/// A `readonly Vec<string>` as `const char *const *` (#3272).
pub const FFI_ARG_STRINGS: u64 = 7;
/// [`FFI_ARG_STRUCTS`] flag: C gets a `const` pointer, nothing goes back.
pub const FFI_STRUCTS_CONST: u64 = 1 << 9;
/// [`FFI_ARG_STRUCTS`] flag: the word is one record passed by pointer
/// (`readonly S` / `mut S`, #3272), not a `Vec` of them.
pub const FFI_STRUCTS_ONE: u64 = 1 << 10;
/// Another argument of the call is the same word, so a buffer is copied,
/// not lent.
pub const FFI_ARG_SHARED: u64 = 1 << 8;

/// [`FFI_ARG_STRUCTS`]'s kind for struct `id` of `size` bytes, with
/// [`FFI_STRUCTS_CONST`] / [`FFI_STRUCTS_ONE`] `flags`.
#[must_use]
pub const fn ffi_arg_structs(id: u32, size: u32, flags: u64) -> u64 {
    FFI_ARG_STRUCTS | flags | ((id as u64 & 0xFFFF) << 16) | ((size as u64) << 32)
}

/// A record of a program's table of bodies (`coil_aot_entries`).
pub mod entry {
    /// Its body id, a `u32`.
    pub const PC: usize = 0;
    /// Its parameters, and the leading ones it reads, `u16`s.
    pub const ARITY: usize = 4;
    pub const READS: usize = 6;
    /// Its result words, a byte.
    pub const RET_WORDS: usize = 8;
    /// Bytes: it may switch tasks, it is a generator's body, it has
    /// `defer`s.
    pub const SUSPENDS: usize = 9;
    pub const GENERATOR: usize = 10;
    pub const CLEANUP: usize = 11;
    /// One past the body id of its two-word twin, `0` for none, a `u32`.
    pub const TWIN: usize = 12;
    /// Its code's address.
    pub const CODE: usize = 16;
    /// Bytes of a record.
    pub const BYTES: usize = 24;
}

/// What a counted store of a value does with counts: the array or instance
/// takes one of its own (`acquire`), the word it held gives one back
/// (`retire`), and the frame drops the one it owned (`discharge`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub acquire: bool,
    pub retire: bool,
    pub discharge: bool,
}

/// The [`Transfer`] of a store of `value` over another word: `owned` is
/// the value the frame owns a count of, if any.
pub fn field_transfer<T: PartialEq>(value: T, owned: Option<T>) -> Transfer {
    let moved = owned.as_ref() == Some(&value);
    Transfer { acquire: !moved, retire: true, discharge: owned.is_some() && !moved }
}

/// The [`Transfer`] of a push of `value`, which replaces nothing.
pub fn push_transfer<T: PartialEq>(value: T, owned: Option<T>) -> Transfer {
    Transfer { retire: false, ..field_transfer(value, owned) }
}

/// How a release frees an instance of `type_id` in place, its fields of
/// these word kinds: `(plain, wide)`, an inline one's packed kinds or a
/// wide one's with its count of fields above them; `0` when the runtime
/// frees it (a kind unknown).
fn class_plan(type_id: u32, row: &[u8]) -> (u32, u32) {
    if row.is_empty() || type_id == 0 || row.len() > INSTANCE_WIDE_FIELDS {
        return (0, 0);
    }
    let mut packed = 0u32;
    for (i, &k) in row.iter().enumerate() {
        if !matches!(k, crate::WORD_SCALAR | crate::WORD_BYTE | crate::WORD_POINTER) {
            return (0, 0);
        }
        packed |= u32::from(k) << (2 * i);
    }
    if row.len() <= INSTANCE_INLINE_FIELDS { (packed, 0) } else { (0, packed | ((row.len() as u32) << 16)) }
}

/// The tables of plain and wide classes of a program, by type index, before
/// any `drop` is registered.
#[must_use]
pub fn class_plans(classes: &[crate::ClassWordKinds]) -> (Vec<u32>, Vec<u32>) {
    let len = classes.iter().map(|c| crate::type_kinds_index(c.type_id) + 1).max().unwrap_or(0);
    let (mut plain, mut wide) = (vec![0; len], vec![0; len]);
    for c in classes {
        let at = crate::type_kinds_index(c.type_id);
        (plain[at], wide[at]) = class_plan(c.type_id, &c.kinds);
    }
    (plain, wide)
}

/// A string object holding `text` as a program places it in its (writable)
/// data (docs/internals/coil-runtime-aot.md): immortal and shared, so no
/// count change touches it and a write copies it first, its hash not yet
/// computed. Its bytes, and for a text too long to hold inline the offset
/// of the word that holds the address of the text's bytes (the program
/// points it at its own copy).
#[must_use]
pub fn static_string_image(text: &str) -> (Vec<u8>, Option<usize>) {
    let s = STRING_SLOTS;
    let mut img = vec![0u8; STRING_BYTES];
    img[HEADER_KIND_OFFSET as usize] = KIND_STRING;
    img[HEADER_FLAGS_OFFSET as usize] = FLAG_SHARED;
    put(&mut img, HEADER_COUNT_OFFSET as u32, &COUNT_IMMORTAL.to_le_bytes());
    if text.len() <= STRING_INLINE_MAX {
        img[s.data_tag_at as usize] = s.inline_tag;
        img[s.inline_len_at as usize] = text.len() as u8;
        put(&mut img, s.inline_bytes_at, text.as_bytes());
        return (img, None);
    }
    img[s.data_tag_at as usize] = s.owned_tag;
    let len = (text.len() as u64).to_le_bytes();
    put(&mut img, s.owned_ptr_at + 8, &len);
    put(&mut img, s.owned_len_at, &len);
    (img, Some(s.owned_ptr_at as usize))
}

/// Write `bytes` at `at` in `img`.
fn put(img: &mut [u8], at: u32, bytes: &[u8]) {
    let at = at as usize;
    img[at..at + bytes.len()].copy_from_slice(bytes);
}

/// One fixed-size object compiled code allocates inline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InlineShape {
    /// An enum's variant (a tuple: [`crate::PRODUCT_TAG`]) with `n` payload
    /// words (1 to [`ENUM_INLINE_ARITY`]), `kinds` their packed word kinds.
    Enum { tag: u32, kinds: crate::PackedKinds, n: u8 },
    /// An instance of a class with `n` fields; they stay zero until stored.
    /// `kinds`: its own kinds of the slots its class leaves unknown.
    Instance { type_id: u32, kinds: crate::PackedKinds, n: u8 },
}

/// How to allocate one [`InlineShape`] inline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineObject {
    /// Index of its nursery class's cursor.
    pub class: u32,
    /// Bytes the cursor moves by (the slot).
    pub slot: u32,
    /// Bytes the heap accounts for it ([`COUNTS_ALLOC_BYTES`]).
    pub size: u32,
    /// The slot's words as a fresh nursery object, header first, with its
    /// payload words zero.
    pub image: Vec<u64>,
    /// Index of the first payload word in the slot.
    pub words_at: u32,
    /// A wide instance names its own tail: the image word that takes the
    /// address, and the tail's offset from the object's.
    pub self_ptr: Option<(u32, u32)>,
}

/// How to allocate `shape` inline; `None` when it does not fit inline (a
/// spilled payload, a fieldless or untyped instance).
#[must_use]
pub fn inline_object(shape: InlineShape) -> Option<InlineObject> {
    let p = PRODUCT_SLOTS;
    let (kind, id_at, id, kinds, n) = match shape {
        InlineShape::Enum { tag, kinds, n } if usize::from(n) <= ENUM_INLINE_ARITY => (p.enum_kind, p.enum_tag_at, tag, kinds, n),
        InlineShape::Instance { type_id, kinds, n } if type_id != 0 && usize::from(n) <= INSTANCE_WIDE_FIELDS => {
            (p.kind, at(l::INSTANCE_TYPE_ID_AT) as u32, type_id, kinds, n)
        }
        _ => return None,
    };
    if n == 0 {
        return None;
    }
    let wide = usize::from(n) > INSTANCE_INLINE_FIELDS;
    let class = at(if wide { l::WIDE_CLASS } else { l::INSTANCE_CLASS }) as u32;
    let slot = INLINE_CLASS_SLOTS[class as usize];
    let mut img = vec![0u8; slot as usize];
    put(&mut img, 0, &young_header(kind).to_le_bytes());
    put(&mut img, id_at, &id.to_le_bytes());
    if wide {
        // The words in the slot's tail, the spill's pointer naming them
        // (written as it is allocated).
        let tail = at(l::WIDE_TAIL_AT) as u32;
        img[p.storage_at as usize] = p.spill_tag;
        put(&mut img, p.spill_len_at, &u64::from(n).to_le_bytes());
        put(&mut img, at(l::STORE_SPILL_KINDS_AT) as u32, &kinds.to_le_bytes());
        return Some(InlineObject { class, slot, size: at(l::WIDE_SIZE) as u32, image: words(&img), words_at: tail / 8, self_ptr: Some((p.spill_ptr_at / 8, tail)) });
    }
    img[p.storage_at as usize] = p.inline_tag;
    img[p.inline_len_at as usize] = n;
    put(&mut img, at(l::STORE_KINDS_AT) as u32, &kinds.to_le_bytes());
    Some(InlineObject { class, slot, size: at(l::INSTANCE_SIZE) as u32, image: words(&img), words_at: p.inline_slots_at / 8, self_ptr: None })
}

fn words(img: &[u8]) -> Vec<u64> {
    img.as_chunks::<8>().0.iter().map(|w| u64::from_le_bytes(*w)).collect()
}

/// How compiled code allocates a short string inline (a slice of up to
/// [`STRING_INLINE_MAX`] bytes): the slot of a fresh nursery empty string
/// from the string class's cursor, then its length byte and its bytes.
#[derive(Clone, Copy, Debug)]
pub struct StringAlloc {
    /// Index of the string class's nursery cursor.
    pub class: u32,
    /// Bytes the cursor moves by (the slot).
    pub slot: u32,
    /// Bytes the heap accounts for an inline string.
    pub size: u32,
    /// The slot's words as a fresh empty string, header first.
    pub image: [u64; STRING_BYTES / 8],
    /// Byte offsets in the slot of the inline length and of the first byte.
    pub len_at: u32,
    pub bytes_at: u32,
    /// Longest string held inline.
    pub max: u32,
}

pub const STRING_ALLOC: StringAlloc = StringAlloc {
    class: at(l::STRING_CLASS) as u32,
    slot: STRING_BYTES as u32,
    size: at(l::STRING_SIZE) as u32,
    image: [young_header(KIND_STRING), 0, 0, 0, 0, 0],
    len_at: STRING_SLOTS.inline_len_at,
    bytes_at: STRING_SLOTS.inline_bytes_at,
    max: STRING_INLINE_MAX as u32,
};

/// What compiled code reads and writes to free, in place of a call, a
/// string whose last owner it drops: one held inline, or a view of a buffer
/// another string still holds. It poisons the header and pushes the slot on
/// the string class's free list.
#[derive(Clone, Copy, Debug)]
pub struct StringFree {
    /// Index of the string class's nursery cursor.
    pub class: u32,
    /// Bytes the heap accounts for an inline string; a view adds its
    /// `accounted` count.
    pub size: u32,
    /// Byte offset of the string's discriminant, and its value for an
    /// inline string and for a view.
    pub tag_at: u32,
    pub inline_tag: u8,
    pub shared_tag: u8,
    /// Byte offsets of a view's buffer pointer and of its `accounted` count
    /// (a `u32`), and in the buffer of its reference count, changed
    /// atomically. The buffer's last owner frees it through the runtime.
    pub buf_at: u32,
    pub accounted_at: u32,
    pub refs_at: u32,
    /// Header word bits the test reads, and the value they must have: the
    /// string kind, the nursery bit, no weak handle.
    pub header_mask: u64,
    pub header_want: u64,
    /// Header word bits a freed slot keeps.
    pub header_keep: u64,
}

pub const STRING_FREE: StringFree = StringFree {
    class: STRING_ALLOC.class,
    size: STRING_ALLOC.size,
    tag_at: STRING_SLOTS.data_tag_at,
    inline_tag: STRING_SLOTS.inline_tag,
    shared_tag: STRING_SLOTS.shared_tag,
    buf_at: STRING_SLOTS.shared_buf_at,
    accounted_at: at(l::STRING_ACCOUNTED_AT) as u32,
    refs_at: at(l::STRING_REFS_AT) as u32,
    header_mask: HEADER_MASK as u64,
    header_want: young_header(KIND_STRING),
    header_keep: HEADER_KEEP as u64,
};

/// A map table (`key_index::map_*`, `docs/internals/key-index.md`): an
/// ordinary `Vec<int>` of header words, then the cells, then one word per
/// slot.
pub mod map_table {
    /// Header words before the cells: `mask` (cells less one), cells in
    /// use, live entries and the seed.
    pub const HEADER: usize = 4;
    /// The header word holding the hash seed the table was made with.
    pub const SEED: usize = 3;
    /// The most cells a table holds: a cell's home is its tag's low bits.
    pub const MAX_CAP: u64 = 1 << 32;
    /// A table grows once twice this shift of its cells in use passes its
    /// cells (`rt.coil`'s `MAP_LOAD_SHIFT`).
    pub const LOAD_SHIFT: u8 = 1;
    /// The `ref` half of a tombstone cell.
    pub const TOMB_REF: u64 = 0xFFFF_FFFF;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_takes_a_count_unless_the_frame_hands_over_its_own() {
        for (owned, acquire, discharge) in [(None, true, false), (Some(7), false, false), (Some(9), true, true)] {
            assert_eq!(push_transfer(7, owned), Transfer { acquire, retire: false, discharge });
            assert_eq!(field_transfer(7, owned), Transfer { acquire, retire: true, discharge });
        }
    }

    #[test]
    fn every_entry_has_a_value() {
        for which in 0..l::ENTRIES {
            assert!(layout_value(which) >= 0, "entry {which}");
        }
        assert_eq!(layout_value(l::ENTRIES), -1);
    }

    /// The header words the releases in Coil test are those of the images
    /// compiled code writes.
    #[test]
    fn images_have_the_headers_a_release_tests() {
        let header = |shape| inline_object(shape).expect("an inline shape").image[0] as i64;
        assert_eq!(header(InlineShape::Enum { tag: 4, kinds: 0, n: 2 }), layout_value(l::ENUM_HEADER_WANT));
        assert_eq!(header(InlineShape::Instance { type_id: 5, kinds: 0, n: 2 }), layout_value(l::INSTANCE_HEADER_WANT));
        assert_eq!(header(InlineShape::Instance { type_id: 5, kinds: 0, n: 8 }), layout_value(l::INSTANCE_HEADER_WANT));
        assert_eq!(STRING_ALLOC.image[0] as i64, layout_value(l::STRING_HEADER_WANT));
        assert_eq!(inline_object(InlineShape::Instance { type_id: 0, kinds: 0, n: 1 }), None);
        assert_eq!(inline_object(InlineShape::Enum { tag: 1, kinds: 0, n: 5 }), None);
    }

    #[test]
    fn a_long_text_has_an_address_word() {
        let long = "0123456789012345678901234567890";
        assert_eq!(static_string_image(&long[..30]).1, None);
        let (img, at) = static_string_image(long);
        assert_eq!(at, Some(16));
        assert_eq!(img[at.unwrap()..][..8], [0; 8]);
    }
}

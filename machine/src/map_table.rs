//! The map table natives (`key_index::map_*`, archive 8.16): one word
//! array that indexes a collection's keys by slot, the cells holding each
//! key's hash beside its slot so a probe compares hashes on the cell's own
//! cache line. Native code runs `map_find`, `map_upsert`, `map_live` and
//! `map_len` in place (`coil-native`, "Map table ops"); these functions are
//! what the MIR interpreter calls and what native code falls back to.
//!
//! Layout of a table `ix` (an ordinary `Vec<int>`, every word a number):
//!
//! | Words | Hold |
//! |-------|------|
//! | `ix[0]` | `mask`: `cap - 1`, `cap` a power of two, at least [`MIN_CAP`] |
//! | `ix[1]` | cells in use: live entries and tombstones |
//! | `ix[2]` | live entries |
//! | `ix[3]` | the hash seed the cells were placed with ([`SEED`]) |
//! | `ix[4..4 + cap]` | cells, one word each: `tag << 32 \| ref`, `ref` is `slot + 1`; `0` empty, [`TOMB_CELL`] a tombstone |
//! | `ix[4 + cap..]` | one word per slot, in insertion order: its cell, or `-1` once removed |
//!
//! A key's `tag` is the high 32 bits of its hash mixed under the table's
//! seed ([`tag`]), and its cell's home the tag's low bits: a probe compares
//! tags and reads one word per cell, and growing places each cell again
//! from its tag alone.
//!
//! The owner keeps keys and values in its own `Vec`s by slot, as with
//! `key_index`. See `docs/internals/key-index.md`, "Map tables".

use common::Value;

use crate::memory::{Gc, Heap, ObjArray, Object};

/// Header words before the cells.
pub const HEADER: usize = 4;
/// The header word holding the table's hash seed (`crate::hash_seed`):
/// the process's seed when the table was made. A table probes with its
/// own seed, so it reads back what it was filled with.
pub const SEED: usize = 3;
const MIN_CAP: usize = 8;
/// Coil's growth threshold, also inlined by both code generators.
pub const LOAD_SHIFT: u8 = include_bytes!(concat!(env!("OUT_DIR"), "/container_limits.bin"))[0];
/// The most cells a table holds: a cell's home is its tag's low bits.
pub const MAX_CAP: u64 = 1 << 32;
/// A slot word once its slot is removed.
const TOMB: i64 = -1;
/// The `ref` half of a tombstone cell, and that cell's word (tag `0`).
pub const TOMB_REF: u64 = 0xFFFF_FFFF;
pub const TOMB_CELL: u64 = TOMB_REF;
/// The most slots a table numbers: `ref` (`slot + 1`) stays under
/// [`TOMB_REF`].
const MAX_SLOTS: usize = (TOMB_REF - 1) as usize;

/// The tag of hash `h` in a table seeded with `seed`: the high 32 bits of
/// [`crate::hash_seed::mix`], so hashes that differ only in high bits
/// (float bit patterns) or by small strides (tuples) still spread.
#[inline(always)]
pub fn tag(h: i64, seed: u64) -> u64 {
    crate::hash_seed::mix(h, seed) >> 32
}

/// The probe start of a cell with tag `t`: its low bits.
#[inline(always)]
fn home(t: u64, mask: usize) -> usize {
    (t as usize) & mask
}

/// A live cell's word: tag `t`, slot `s`.
#[inline(always)]
fn cell(t: u64, s: usize) -> Value {
    Value::from(((t << 32) | (s as u64 + 1)) as i64)
}

/// A cell's `ref` half: `slot + 1`, `0` empty, [`TOMB_REF`] a tombstone.
#[inline(always)]
fn ref_of(c: Value) -> u64 {
    c.bits() & TOMB_REF
}

/// The seed table `ix` was made with.
fn seed_of(ix: &[Value]) -> u64 {
    ix[SEED].as_int() as u64
}

/// The private Coil planner chooses a fresh or rebuilt table's size.
/// Only bounded scalar facts cross the call. The host checks the table
/// invariants and target width before allocating any backing storage.
fn cap_for(n: usize, current: usize) -> usize {
    assert!(
        (n as u64) < MAX_CAP / 2,
        "map table: more than 2^31 entries"
    );
    let cap = planned_capacity(n, current);
    assert!(cap as u64 <= MAX_CAP);
    cap
}

/// Legacy indexes have no packed 32-bit slot number. Both layouts use
/// the same growth policy and must fit the target's physical word array.
pub(crate) fn planned_capacity(n: usize, current: usize) -> usize {
    unsafe extern "C" {
        fn coil_bootstrap_rc_map_capacity(ctx: *const u64, entries: u64, current: u64) -> u64;
    }
    assert!((n as u64) < (1 << 60), "map capacity overflow");
    // SAFETY: n is bounded, current is zero or a validated power of two,
    // and the private planner does not read the context.
    let cap = unsafe { coil_bootstrap_rc_map_capacity(std::ptr::null(), n as u64, current as u64) };
    assert!(cap.is_power_of_two() && cap >= current as u64);
    assert!(cap >= MIN_CAP as u64 && cap / 2 > n as u64);
    usize::try_from(cap).expect("map table capacity exceeds target width")
}

/// A well-formed table's cell count: `mask + 1` a power of two and the
/// words long enough for the cells.
pub fn table_cap(ix: &[Value]) -> Option<usize> {
    let mask = usize::try_from(ix.first()?.as_int()).ok()?;
    let cap = mask.checked_add(1)?;
    (cap.is_power_of_two() && cap as u64 <= MAX_CAP && ix.len() >= HEADER.checked_add(cap)?)
        .then_some(cap)
}

fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).copied().unwrap_or(Value::from(0i64))
}

fn array(heap: &Heap, v: Value) -> Option<Gc<ObjArray>> {
    match heap.find_object_by_addr(v.bits()) {
        Some(Object::Array(gc)) => Some(gc),
        _ => None,
    }
}

/// The words of a well-formed table, for writing, and its cell count.
fn table_mut(gc: &Gc<ObjArray>) -> Option<(&mut crate::RawBuf<Value>, usize)> {
    let cap = table_cap(gc.as_ref().words()?)?;
    Some((gc.payload_mut().words_mut(), cap))
}

/// A fresh table with `cap` cells and room for `room` slots before its
/// storage grows, seeded with `seed`. A recycled small buffer may still
/// contain old bytes. Initialize only the header and cells, leaving the slot room spare.
fn fresh(cap: usize, room: usize, seed: u64) -> crate::RawBuf<Value> {
    let len = HEADER + cap;
    let mut ix = crate::memory::rawbuf::with_capacity(len + room);
    ix.resize(len, Value::from(0u64));
    ix[0] = Value::from((cap - 1) as i64);
    ix[SEED] = Value::from(seed as i64);
    ix
}

/// `key_index::map_table(n) -> Vec<int>`: an empty table with room for `n`
/// entries before it grows.
pub fn host_map_table(heap: &mut Heap, args: &[Value]) -> Value {
    // As `key_index::table`: no presize past 2^28 entries (wasm32).
    let n = arg(args, 0).as_int().clamp(0, 1 << 28) as usize;
    let words = fresh(cap_for(n, 0), n, crate::hash_seed::seed());
    let (obj, _) = heap.alloc(
        ObjArray::from_raw_words(words).of_kind(common::WORD_SCALAR),
        Object::Array,
    );
    Value::from(obj.addr())
}

/// Whether two key words are equal under `mode` (`common::KEY_EQ_*`).
fn same_key(heap: &Heap, mode: i64, a: Value, b: Value) -> bool {
    match mode {
        common::KEY_EQ_WORD => a.bits() == b.bits(),
        common::KEY_EQ_STRING => a.bits() == b.bits() || string_eq(heap, a, b),
        common::KEY_EQ_TAG => a.bits() == b.bits() || crate::key_index::tag_eq(heap, a, b),
        _ => false,
    }
}

/// Whether `a` and `b` are strings with the same contents.
fn string_eq(heap: &Heap, a: Value, b: Value) -> bool {
    match (
        heap.find_object_by_addr(a.bits()),
        heap.find_object_by_addr(b.bits()),
    ) {
        (Some(Object::String(ga)), Some(Object::String(gb))) => {
            ga.as_ref().data == gb.as_ref().data
        }
        _ => false,
    }
}

/// The slot of the key equal to `k` (hash `h`) in `keys`, or `-1`.
fn find(heap: &Heap, ix: &[Value], cap: usize, keys: &[Value], h: i64, k: Value, mode: i64) -> i64 {
    let mask = cap - 1;
    let t = tag(h, seed_of(ix));
    let mut i = home(t, mask);
    for _ in 0..cap {
        let c = ix[HEADER + i];
        if c.bits() == 0 {
            return -1;
        }
        let r = ref_of(c);
        if c.bits() >> 32 == t && r != TOMB_REF {
            let s = (r - 1) as usize;
            if keys.get(s).is_some_and(|&x| same_key(heap, mode, x, k)) {
                return s as i64;
            }
        }
        i = (i + 1) & mask;
    }
    -1
}

/// `key_index::map_find(ix, keys, h, k, mode) -> int`: the slot whose key
/// in `keys` equals `k` (hash `h`), comparing by `mode` (what `eq_mode`
/// gave), or `-1`. Mode `0` finds nothing: the caller probes and compares.
pub fn host_map_find(heap: &mut Heap, args: &[Value]) -> Value {
    let (Some(tg), Some(kg)) = (array(heap, arg(args, 0)), array(heap, arg(args, 1))) else {
        return Value::from(-1i64);
    };
    let (Some(ix), Some(keys)) = (tg.as_ref().words(), kg.as_ref().words()) else {
        return Value::from(-1i64);
    };
    let Some(cap) = table_cap(ix) else {
        return Value::from(-1i64);
    };
    let (h, k, mode) = (arg(args, 2).as_int(), arg(args, 3), arg(args, 4).as_int());
    Value::from(find(heap, ix, cap, keys, h, k, mode))
}

/// Rebuild the cells of `ix` at `cap` cells over the live slots. With
/// `renumber`, the removed slots are dropped and the live ones numbered
/// from `0` in order; otherwise every slot keeps its number.
fn rebuild(ix: &mut crate::RawBuf<Value>, old_cap: usize, cap: usize, renumber: bool) {
    let tail = HEADER + old_cap;
    let slots = ix.len() - tail;
    // Room for the slots the new cells take before they grow again.
    let room = (cap >> LOAD_SHIFT).max(slots + 1);
    let seed = seed_of(ix);
    let mut out = fresh(cap, room, seed);
    let mask = cap - 1;
    let (head, slot_words) = ix.split_at(tail);
    let old_cells = &head[HEADER..];
    // The new slot words go after the cells, written while the cells fill.
    let mut words: Vec<Value> = Vec::with_capacity(slots);
    {
        let cells = &mut out[HEADER..HEADER + cap];
        for c in slot_words {
            let Ok(c) = usize::try_from(c.as_int()) else {
                if !renumber {
                    words.push(Value::from(TOMB));
                }
                continue;
            };
            let t = old_cells[c].bits() >> 32;
            let mut i = home(t, mask);
            while cells[i].bits() != 0 {
                i = (i + 1) & mask;
            }
            cells[i] = cell(t, words.len());
            words.push(Value::from(i as i64));
        }
    }
    let used = words.iter().filter(|w| w.as_int() >= 0).count() as i64;
    out.extend_from_slice(&words);
    out[1] = Value::from(used);
    out[2] = Value::from(used);
    *ix = out;
}

/// Register a new slot with hash `h` (the caller has checked its key is
/// absent): grow when the cells would pass half full, take the first empty
/// or tombstone cell of its probe sequence. Returns the slot.
fn add(ix: &mut crate::RawBuf<Value>, cap: usize, h: i64) -> i64 {
    let used = ix[1].as_int().max(0) as usize;
    let cap = if (used + 1) << LOAD_SHIFT > cap {
        let live = ix[2].as_int().max(0) as usize;
        let new_cap = cap_for(live + 1, cap);
        rebuild(ix, cap, new_cap, false);
        new_cap
    } else {
        cap
    };
    let mask = cap - 1;
    let t = tag(h, seed_of(ix));
    let mut i = home(t, mask);
    loop {
        let c = ix[HEADER + i].bits();
        if c == 0 || c & TOMB_REF == TOMB_REF {
            let s = ix.len() - (HEADER + cap);
            assert!(s < MAX_SLOTS, "map table: more than 2^32 - 2 slots");
            crate::memory::reserve_elements(ix, 1);
            #[cfg(feature = "map-put-route-check")]
            if c != 0 {
                eprintln!("put reuse");
            }
            ix[HEADER + i] = cell(t, s);
            if c == 0 {
                ix[1] = Value::from(ix[1].as_int() + 1);
            }
            ix[2] = Value::from(ix[2].as_int() + 1);
            ix.push(Value::from(i as i64));
            return s as i64;
        }
        i = (i + 1) & mask;
    }
}

/// `key_index::map_add(ix, h) -> int`: a new slot for a key with hash `h`
/// the caller checked is absent; grows the table. `-1` for a malformed
/// table.
pub fn host_map_add(heap: &mut Heap, args: &[Value]) -> Value {
    let Some(mut tg) = array(heap, arg(args, 0)) else {
        return Value::from(-1i64);
    };
    let Some((ix, cap)) = table_mut(&tg) else {
        return Value::from(-1i64);
    };
    let s = add(ix, cap, arg(args, 1).as_int());
    heap.account_array(tg.as_mut());
    Value::from(s)
}

/// `key_index::map_upsert(ix, keys, h, k, mode) -> int`: the slot of `k`
/// as `map_find` gives it, or, when `k` is absent, a new slot `s` (the
/// number of slots so far) registered for it and `-1 - s` returned: the
/// caller then pushes `k` and its value. Mode `0` registers without looking.
pub fn host_map_upsert(heap: &mut Heap, args: &[Value]) -> Value {
    let (t, kv) = (arg(args, 0), arg(args, 1));
    if t.bits() == kv.bits() {
        return Value::from(-1i64);
    }
    let (Some(mut tg), Some(kg)) = (array(heap, t), array(heap, kv)) else {
        return Value::from(-1i64);
    };
    let (h, k, mode) = (arg(args, 2).as_int(), arg(args, 3), arg(args, 4).as_int());
    let found = match (tg.as_ref().words(), kg.as_ref().words()) {
        (Some(ix), Some(keys)) => match table_cap(ix) {
            Some(cap) => find(heap, ix, cap, keys, h, k, mode),
            None => return Value::from(-1i64),
        },
        _ => return Value::from(-1i64),
    };
    if found >= 0 {
        return Value::from(found);
    }
    let Some((ix, cap)) = table_mut(&tg) else {
        return Value::from(-1i64);
    };
    let s = add(ix, cap, h);
    heap.account_array(tg.as_mut());
    Value::from(-1 - s)
}

/// `key_index::map_probe(ix, h, after) -> int`: the next live slot whose
/// hash is `h`, in probe order after slot `after` (`-1` starts at the
/// first), or `-1`. The caller compares the candidate's key with `==`.
pub fn host_map_probe(heap: &mut Heap, args: &[Value]) -> Value {
    let Some(tg) = array(heap, arg(args, 0)) else {
        return Value::from(-1i64);
    };
    let Some(ix) = tg.as_ref().words() else {
        return Value::from(-1i64);
    };
    let Some(cap) = table_cap(ix) else {
        return Value::from(-1i64);
    };
    let (h, after) = (arg(args, 1).as_int(), arg(args, 2).as_int());
    let mask = cap - 1;
    let t = tag(h, seed_of(ix));
    let mut i = home(t, mask);
    let mut past = after < 0;
    for _ in 0..cap {
        let c = ix[HEADER + i];
        if c.bits() == 0 {
            break;
        }
        let r = ref_of(c);
        if r != TOMB_REF {
            let s = (r - 1) as i64;
            if past {
                if c.bits() >> 32 == t {
                    return Value::from(s);
                }
            } else if s == after {
                past = true;
            }
        }
        i = (i + 1) & mask;
    }
    Value::from(-1i64)
}

/// Slot `s`'s cell in a well-formed table, when the slot is live.
fn live_cell(ix: &[Value], cap: usize, s: i64) -> Option<usize> {
    let s = usize::try_from(s).ok()?;
    let c = ix.get(HEADER + cap + s)?.as_int();
    usize::try_from(c).ok().filter(|&c| c < cap)
}

/// `key_index::map_live(ix, s) -> bool`: whether slot `s` holds a key.
pub fn host_map_live(heap: &mut Heap, args: &[Value]) -> Value {
    let live = array(heap, arg(args, 0)).is_some_and(|tg| {
        tg.as_ref().words().is_some_and(|ix| {
            table_cap(ix).is_some_and(|cap| live_cell(ix, cap, arg(args, 1).as_int()).is_some())
        })
    });
    Value::from(live)
}

/// `key_index::map_len(ix) -> int`: the number of live entries.
pub fn host_map_len(heap: &mut Heap, args: &[Value]) -> Value {
    let n = array(heap, arg(args, 0))
        .and_then(|tg| {
            let ix = tg.as_ref().words()?;
            table_cap(ix)?;
            Some(ix[2].as_int())
        })
        .unwrap_or(0);
    Value::from(n)
}

/// `key_index::map_remove(ix, s) -> bool`: removes live slot `s`, leaving a
/// tombstone in its cell; other slots keep their numbers. False when the
/// slot was not live.
pub fn host_map_remove(heap: &mut Heap, args: &[Value]) -> Value {
    let Some(tg) = array(heap, arg(args, 0)) else {
        return Value::from(false);
    };
    let Some(cap) = tg.as_ref().words().and_then(table_cap) else {
        return Value::from(false);
    };
    let s = arg(args, 1).as_int();
    let Some(c) = tg.as_ref().words().and_then(|ix| live_cell(ix, cap, s)) else {
        return Value::from(false);
    };
    let Some((ix, _)) = table_mut(&tg) else {
        return Value::from(false);
    };
    #[cfg(feature = "map-route-check")]
    eprintln!("map-index remove");
    ix[HEADER + c] = Value::from(TOMB_CELL as i64);
    ix[HEADER + cap + s as usize] = Value::from(TOMB);
    ix[2] = Value::from(ix[2].as_int() - 1);
    Value::from(true)
}

/// `key_index::map_compact(ix) -> int`: drops the removed slots and numbers
/// the live ones from `0` in order (the owner has compacted its own `Vec`s
/// the same way), rebuilding the cells. Returns the live count.
pub fn host_map_compact(heap: &mut Heap, args: &[Value]) -> Value {
    let Some(mut tg) = array(heap, arg(args, 0)) else {
        return Value::from(-1i64);
    };
    let Some((ix, cap)) = table_mut(&tg) else {
        return Value::from(-1i64);
    };
    #[cfg(feature = "map-route-check")]
    eprintln!("map-index compact {}", ix[2].as_int());
    rebuild(ix, cap, cap, true);
    let n = ix[2].as_int();
    heap.account_array(tg.as_mut());
    Value::from(n)
}

/// `key_index::map_clear(ix) -> unit`: no entries and no slots; the table
/// keeps its cell count.
pub fn host_map_clear(heap: &mut Heap, args: &[Value]) -> Value {
    if let Some(tg) = array(heap, arg(args, 0))
        && let Some((ix, cap)) = table_mut(&tg)
    {
        ix.truncate(HEADER + cap);
        ix[HEADER..].fill(Value::from(0i64));
        ix[1] = Value::from(0i64);
        ix[2] = Value::from(0i64);
    }
    Value::from(0i64)
}

/// The table, keys and values of the map object `m`: a class instance
/// whose fields 0, 1 and 2 hold them.
fn map_fields(heap: &Heap, m: Value) -> Option<[Value; 3]> {
    let Some(Object::Instance(gc)) = heap.find_object_by_addr(m.bits()) else {
        return None;
    };
    let inst = gc.as_ref();
    Some([inst.slot(0)?, inst.slot(1)?, inst.slot(2)?])
}

/// Field `i` of the map object `m` made unique for a write, as `Cow` with a
/// field makes it (`coil_native_cow_field`): a shared one is copied and
/// the copy written back. Returns the field's array as it now is.
fn unique_field(heap: &mut Heap, m: Value, i: usize) -> Option<Gc<ObjArray>> {
    let Some(Object::Instance(mut gc)) = heap.find_object_by_addr(m.bits()) else {
        return None;
    };
    let v = gc.as_ref().slot(i)?;
    let v = match heap.cow_unique(v) {
        Some(copy) => {
            let before = heap.rc_before(m);
            gc.as_mut().set_slot(i, copy);
            heap.rc_after(before);
            copy
        }
        None => v,
    };
    array(heap, v)
}

/// An array of one word per element (not a lane array).
fn one_word(gc: &Gc<ObjArray>) -> bool {
    gc.as_ref().lanes() == 1
}

/// A new slot owns the key and value independently. A hit only
/// displaces a value. The host validates words and executes these actions.
#[derive(Clone, Copy)]
pub struct PutPlan(u8);

impl PutPlan {
    pub fn append(key: bool, value: bool) -> Self {
        Self::lookup(key, value, true)
    }

    pub fn replace(value: bool) -> Self {
        Self::lookup(false, value, false)
    }

    fn lookup(key: bool, value: bool, append: bool) -> Self {
        const PLANS: &[u8; 8] = include_bytes!(concat!(env!("OUT_DIR"), "/map_transfers.bin"));
        Self(PLANS[usize::from(key) | usize::from(value) << 1 | usize::from(append) << 2])
    }

    pub fn take_key(self) -> bool {
        self.0 & 1 != 0
    }
    pub fn take_value(self) -> bool {
        self.0 & 2 != 0
    }
    pub fn drop_value(self) -> bool {
        self.0 & 4 != 0
    }

    pub fn probe(self) -> i64 {
        PUT_ROUTE_BASE + i64::from(self.0)
    }
}

pub const PUT_ROUTE_CHECK: bool = cfg!(feature = "map-put-route-check");
pub const PUT_ROUTE_BASE: i64 = 1 << 34;

fn may_own(gc: Gc<ObjArray>) -> bool {
    matches!(
        gc.as_ref().elem_kind(),
        common::WORD_POINTER | common::WORD_UNKNOWN
    )
}

fn append_word(heap: &mut Heap, mut gc: Gc<ObjArray>, v: Value, acquire: bool) {
    gc.as_mut().push(v);
    if acquire {
        heap.rc_inc_word(v, gc.as_ref().elem_kind());
    }
    heap.account_array(gc.as_mut());
}

/// `key_index::map_put(m, h, k, v, mode, vmode, replace) -> int`: finds `k`
/// (hash `h`, compared by `mode`, `1`, `2` or `3` as `eq_mode` gives them) in the
/// map object `m` and returns its slot `s`, storing `v` as its value first
/// when `replace`; or, when `k` is absent, adds it with value `v` in a new
/// slot `s` (the number of slots so far) and returns `-1 - s`. Each field
/// it writes is made unique first. `vmode` is `map_word_mode` of the value
/// type (`1` or `2`): native code reads it; here each store counts its
/// word by the array's element kind. A malformed map (or another `mode`)
/// is left as it is and gives `-1`.
pub fn host_map_put(heap: &mut Heap, args: &[Value]) -> Value {
    let malformed = Value::from(-1i64);
    let m = arg(args, 0);
    let (h, k, v, mode, replace) = (
        arg(args, 1).as_int(),
        arg(args, 2),
        arg(args, 3),
        arg(args, 4).as_int(),
        arg(args, 6).as_int() != 0,
    );
    if !matches!(
        mode,
        common::KEY_EQ_WORD | common::KEY_EQ_STRING | common::KEY_EQ_TAG
    ) {
        return malformed;
    }
    let Some([t, kv, vv]) = map_fields(heap, m) else {
        return malformed;
    };
    if t.bits() == kv.bits() || t.bits() == vv.bits() || kv.bits() == vv.bits() {
        return malformed;
    }
    let (Some(tg), Some(kg), Some(vg)) = (array(heap, t), array(heap, kv), array(heap, vv)) else {
        return malformed;
    };
    if !one_word(&kg) || !one_word(&vg) {
        return malformed;
    }
    let (found, slots) = match (tg.as_ref().words(), kg.as_ref().words()) {
        (Some(ix), Some(keys)) => match table_cap(ix) {
            Some(cap) => (
                find(heap, ix, cap, keys, h, k, mode),
                ix.len() - (HEADER + cap),
            ),
            None => return malformed,
        },
        _ => return malformed,
    };
    if found >= 0 {
        if replace {
            let Some(mut vg) = unique_field(heap, m, 2) else {
                return malformed;
            };
            let Some(old) = vg.as_ref().read_indexed(found, false) else {
                return malformed;
            };
            vg.as_mut().store_indexed(found, v, false);
            if heap.rc_counting() {
                let plan = PutPlan::replace(may_own(vg));
                // The existing word transfer handles a certified local
                // same-owner carry and the retain-before-retire pair.
                if plan.take_value() && plan.drop_value() {
                    heap.rc_replace_element(old, v, vg.as_ref().elem_kind());
                }
                #[cfg(feature = "map-put-route-check")]
                eprintln!("put coil helper {}", plan.0);
            }
        }
        return Value::from(found);
    }
    // A new slot's key and value go at its number: both `Vec`s must hold
    // one element per slot, as the inline path checks.
    if kg.as_ref().len() != slots || vg.as_ref().len() != slots {
        return malformed;
    }
    let (Some(mut tg), Some(kg), Some(vg)) = (
        unique_field(heap, m, 0),
        unique_field(heap, m, 1),
        unique_field(heap, m, 2),
    ) else {
        return malformed;
    };
    let Some((ix, cap)) = table_mut(&tg) else {
        return malformed;
    };
    let s = add(ix, cap, h);
    heap.account_array(tg.as_mut());
    let plan = PutPlan::append(may_own(kg), may_own(vg));
    let counting = heap.rc_counting();
    append_word(heap, kg, k, counting && plan.take_key());
    append_word(heap, vg, v, counting && plan.take_value());
    #[cfg(feature = "map-put-route-check")]
    eprintln!("put coil helper {}", plan.0);
    Value::from(-1 - s)
}

/// `key_index::word_mode(v) -> int`: the compiler folds every call it
/// plans (`common::WORD_MODE_*`); one it could not fold (a type parameter)
/// answers [`common::WORD_MODE_OTHER`], so the caller takes the general path.
pub fn host_map_word_mode(_heap: &mut Heap, _args: &[Value]) -> Value {
    Value::from(common::WORD_MODE_OTHER)
}

/// HostInvoke wiring for `key_index::map_*` (archive 8.16 and 8.19), after
/// `thread_par_room`.
pub const MAP_TABLE_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::MAP_TABLE_NATIVE, 1, host_map_table),
    (common::MAP_FIND_NATIVE, 5, host_map_find),
    (common::MAP_UPSERT_NATIVE, 5, host_map_upsert),
    (common::MAP_PROBE_NATIVE, 3, host_map_probe),
    (common::MAP_ADD_NATIVE, 2, host_map_add),
    (common::MAP_LIVE_NATIVE, 2, host_map_live),
    (common::MAP_LEN_NATIVE, 1, host_map_len),
    (common::MAP_REMOVE_NATIVE, 2, host_map_remove),
    (common::MAP_COMPACT_NATIVE, 1, host_map_compact),
    (common::MAP_CLEAR_NATIVE, 1, host_map_clear),
    (common::MAP_PUT_NATIVE, 7, host_map_put),
    (common::MAP_WORD_MODE_NATIVE, 1, host_map_word_mode),
];

#[cfg(test)]
#[path = "map_table.tests.rs"]
mod tests;

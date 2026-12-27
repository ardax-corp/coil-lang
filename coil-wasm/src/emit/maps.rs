//! Host natives compiled wasm code runs in place, as native code does
//! (`coil-native`'s `lower_map_op`, `docs/internals/native.md`, "Map table
//! ops"): a string's hash, `hash_combine`, and the map table's length,
//! live test, probe, find, upsert and put. Each reads what the native reads
//! and gives the same result; an upsert or a put also writes what the
//! native writes when no growth is due and the storage has room. Anything
//! else (a malformed table, a full one, an object of another heap) leaves
//! the op to the host call ([`Lower::host_call`]).

use compiler::native_mir::{MirConst, MirFunc, MirInst, MirTy, ValueId, ty_of};
use machine::hash_seed::{COMBINE_K, COMBINE_SHIFT, MIX_K};
use machine::map_table::{HEADER, MAX_CAP, SEED, TOMB_REF};

use super::{Frame, Lower, lay, string_at};
use crate::enc::{self, Code};

const LOW: i64 = 0xFFFF_FFFF;
/// Byte offset of a table's first cell from its words.
const CELLS_AT: u32 = HEADER as u32 * 8;

/// A host call run in place.
#[derive(Clone, Copy, Debug)]
pub(super) enum MapOp {
    /// `hash_string`: the string's cached hash, or its bytes hashed here.
    StrHash,
    /// `hash_combine`, with no call at all.
    Combine,
    Len,
    Live,
    /// `map_probe` from the key's home (`after < 0`).
    Probe,
    /// `map_find`, keys compared as words or as strings.
    Find { string: bool },
    Upsert { string: bool },
    /// `map_put`: `object` when the value may name an object, `replace`
    /// when a found key's value is overwritten.
    Put { string: bool, object: bool, replace: bool },
}

/// The constant `v` holds, when a `Const` defines it.
fn const_i64(f: &MirFunc, v: ValueId) -> Option<i64> {
    f.blocks.iter().flat_map(|b| &b.insts).find_map(|i| match i {
        MirInst::Const { dest, c: MirConst::I64(k) } if *dest == v => Some(*k),
        _ => None,
    })
}

/// Which in-place op host call `native_id(args)` is, as native code
/// picks one (`coil-native`'s `map_op`).
pub(super) fn map_op(f: &MirFunc, native_id: u16, args: &[ValueId], dest_hi: bool) -> Option<MapOp> {
    if dest_hi {
        return None;
    }
    let mode = |at: usize| match args.get(at).and_then(|&m| const_i64(f, m)) {
        Some(common::KEY_EQ_WORD) => Some(false),
        Some(common::KEY_EQ_STRING) => Some(true),
        _ => None,
    };
    match (native_id, args.len()) {
        (common::HASH_STRING_ID, 1) => Some(MapOp::StrHash),
        (common::HASH_COMBINE_ID, 2) => Some(MapOp::Combine),
        (common::MAP_LEN_ID, 1) => Some(MapOp::Len),
        (common::MAP_LIVE_ID, 2) => Some(MapOp::Live),
        (common::MAP_PROBE_ID, 3) => Some(MapOp::Probe),
        (common::MAP_FIND_ID, 5) => mode(4).map(|string| MapOp::Find { string }),
        (common::MAP_UPSERT_ID, 5) => mode(4).map(|string| MapOp::Upsert { string }),
        (common::MAP_PUT_ID, 7) => {
            let string = mode(4)?;
            let object = match const_i64(f, args[5])? {
                common::WORD_MODE_NUMBER => false,
                common::WORD_MODE_OBJECT => true,
                _ => return None,
            };
            let replace = match const_i64(f, args[6])? {
                0 => false,
                1 => true,
                _ => return None,
            };
            Some(MapOp::Put { string, object, replace })
        }
        _ => None,
    }
}

/// The locals the in-place ops use, made once per body.
#[derive(Clone, Copy)]
pub(super) struct Locals {
    // `i32`: the table's words, the keys' and the values', an object.
    p: u32,
    kp: u32,
    vp: u32,
    o: u32,
    // `i64`.
    len: u32,
    room: u32,
    mask: u32,
    klen: u32,
    kcap: u32,
    vlen: u32,
    vcap: u32,
    tag: u32,
    i: u32,
    seen: u32,
    tomb: u32,
    c: u32,
    s: u32,
    kw: u32,
    res: u32,
    a: u32,
    key: u32,
    ix: u32,
    keys: u32,
    vals: u32,
    k: u32,
    v: u32,
    old: u32,
}

impl Lower<'_> {
    pub(super) fn local(&mut self, t: u8) -> u32 {
        let i = 1 + self.f.params.len() as u32 + self.locals.len() as u32;
        self.locals.push(t);
        i
    }

    fn map_locals(&mut self) -> Locals {
        if let Some(m) = self.maps {
            return m;
        }
        let [p, kp, vp, o] = [0; 4].map(|_| self.local(enc::I32));
        let mut w = || self.local(enc::I64);
        let m = Locals {
            p,
            kp,
            vp,
            o,
            len: w(),
            room: w(),
            mask: w(),
            klen: w(),
            kcap: w(),
            vlen: w(),
            vcap: w(),
            tag: w(),
            i: w(),
            seen: w(),
            tomb: w(),
            c: w(),
            s: w(),
            kw: w(),
            res: w(),
            a: w(),
            key: w(),
            ix: w(),
            keys: w(),
            vals: w(),
            k: w(),
            v: w(),
            old: w(),
        };
        self.maps = Some(m);
        m
    }

    /// Set `to` from `v`'s word (a `float` by its bits).
    fn word_into(&mut self, v: ValueId, to: u32) {
        self.get(v);
        if ty_of(self.f, v) == MirTy::F64 {
            self.c.raw(enc::I64_REINTERPRET_F64);
        }
        self.c.local_set(to);
    }

    /// Open a block the structured context counts (a park check inside
    /// branches past it).
    fn open(&mut self) {
        self.c.block();
        self.ctx.push(Frame::If);
    }

    fn open_loop(&mut self) {
        self.c.loop_();
        self.ctx.push(Frame::If);
    }

    fn open_if(&mut self) {
        self.c.if_();
        self.ctx.push(Frame::If);
    }

    fn close(&mut self) {
        self.c.end();
        self.ctx.pop();
    }

    /// The word storage of the array in local `w` (an `i64`): its pointer
    /// in `ptr`, its length in `len` and its capacity in `cap`; anything
    /// but this heap's array of words branches to `slow`.
    fn array_words(&mut self, w: u32, ptr: u32, len: u32, cap: Option<u32>, slow: u32, m: Locals) {
        let e = self.env;
        let l = |i: usize| e.layout[i];
        self.c.local_get(w).i64_eqz().br_if(slow);
        self.in_span(w, m.o);
        self.c.i32_eqz().br_if(slow);
        self.c.local_get(w).raw(enc::I32_WRAP_I64).local_tee(m.o).i32_load8_u(l(lay::A_KIND_AT)).i32_const(l(lay::A_KIND) as i32).raw(enc::I32_NE).br_if(slow);
        self.c.local_get(m.o).i32_load8_u(l(lay::A_DATA_AT)).i32_const(l(lay::A_WORDS_TAG) as i32).raw(enc::I32_NE).br_if(slow);
        self.c.local_get(m.o).i32_load(l(lay::A_PTR_AT)).local_set(ptr);
        self.c.local_get(m.o).i32_load(l(lay::A_LEN_AT)).raw(enc::I64_EXTEND_I32_U).local_set(len);
        if let Some(cap) = cap {
            self.c.local_get(m.o).i32_load(l(lay::A_CAP_AT)).raw(enc::I64_EXTEND_I32_U).local_set(cap);
        }
    }

    /// A well-formed map table in local `ix` (`machine::map_table::table_cap`):
    /// its words in `p`, `len` and `room`, its mask in `mask`.
    fn table_words(&mut self, ix: u32, slow: u32, m: Locals) {
        self.array_words(ix, m.p, m.len, Some(m.room), slow, m);
        self.c.local_get(m.len).i64_const(HEADER as i64).raw(enc::I64_LT_U).br_if(slow);
        self.c.local_get(m.p).i64_load(0).local_tee(m.mask).i64_const(MAX_CAP as i64).raw(enc::I64_GE_U).br_if(slow);
        // `mask + 1` a power of two, the words long enough for the cells.
        self.c.local_get(m.mask).local_get(m.mask).i64_const(1).raw(enc::I64_ADD).raw(enc::I64_AND).i64_eqz().i32_eqz().br_if(slow);
        self.c.local_get(m.len).local_get(m.mask).i64_const(1 + HEADER as i64).raw(enc::I64_ADD).raw(enc::I64_LT_U).br_if(slow);
    }

    /// `fold_mul` of the two words on the stack.
    fn fold(&mut self) {
        self.c.call(self.env.fold_mul);
    }

    /// The key's tag in `tag` and its home cell in `i`, from hash `h` (a
    /// local) under the table's seed (`map_table::tag`, `map_table::home`).
    fn home(&mut self, h: u32, m: Locals) {
        // `a` holds the seed.
        self.c.local_get(m.p).i64_load(SEED as u32 * 8).local_set(m.a);
        self.c.local_get(h).local_get(m.a).raw(enc::I64_XOR).i64_const(MIX_K as i64);
        self.fold();
        self.c.local_get(m.a).i64_const(32).raw(enc::I64_ROTL).raw(enc::I64_XOR).i64_const(COMBINE_K as i64);
        self.fold();
        self.c.i64_const(32).raw(enc::I64_SHR_U).local_tee(m.tag).local_get(m.mask).raw(enc::I64_AND).local_set(m.i);
    }

    /// Push the address of cell `i`'s word (load or store at [`CELLS_AT`]).
    fn cell_at(&mut self, i: u32, m: Locals) {
        self.c.local_get(m.p).local_get(i).raw(enc::I32_WRAP_I64).i32_const(3).raw(enc::I32_SHL).i32_add();
    }

    /// Push the address of word `i` (a local) of the words at `ptr`.
    fn word_at(&mut self, ptr: u32, i: u32) {
        self.c.local_get(ptr).local_get(i).raw(enc::I32_WRAP_I64).i32_const(3).raw(enc::I32_SHL).i32_add();
    }

    /// `machine::hash_seed::hash_bytes` of the string in local `s` under
    /// the context's seed, into `res`: 8-byte chunks folded in a loop, then
    /// the last 1 to 8 bytes as one word.
    fn hash_bytes(&mut self, s: u32, m: Locals) {
        let sp = self.env.sp;
        self.c.global_get(sp).i32_const(16).i32_sub().local_tee(self.spt).global_set(sp);
        self.c.local_get(s).local_get(self.spt).call(self.env.helper("coil_native_str_view")).drop_();
        self.c.local_get(self.spt).i64_load(0).raw(enc::I32_WRAP_I64).local_set(m.kp);
        self.c.local_get(self.spt).i64_load(8).local_set(m.klen);
        self.release(16);
        let (p, n) = (m.kp, m.klen);
        self.ctx();
        self.c.i64_load(self.env.hash_seed).local_tee(m.a).i64_const(32).raw(enc::I64_ROTL).i64_const(COMBINE_K as i64).raw(enc::I64_XOR).local_set(m.key);
        self.c.local_get(m.a).i64_const(MIX_K as i64).raw(enc::I64_XOR).local_get(n).raw(enc::I64_XOR).local_set(m.a);
        self.c.i64_const(0).local_set(m.i);
        // while i + 8 < n: a = fold(a ^ word(i), key)
        self.c.block().loop_();
        self.c.local_get(m.i).i64_const(8).raw(enc::I64_ADD).local_get(n).raw(enc::I64_GE_U).br_if(1);
        self.c.local_get(m.a).local_get(p).local_get(m.i).raw(enc::I32_WRAP_I64).i32_add().i64_load_unaligned(0).raw(enc::I64_XOR).local_get(m.key);
        self.fold();
        self.c.local_set(m.a);
        self.c.local_get(m.i).i64_const(8).raw(enc::I64_ADD).local_set(m.i).br(0);
        self.c.end().end();
        // The last word in `kw`: 8+ bytes, 4 to 7, 1 to 3, or none.
        let end = |c: &mut Code, back: i32| {
            c.local_get(p).local_get(n).raw(enc::I32_WRAP_I64).i32_add().i32_const(back).i32_sub();
        };
        self.c.i64_const(0).local_set(m.kw);
        self.c.local_get(n).i64_const(8).raw(enc::I64_GE_U).if_();
        end(&mut self.c, 8);
        self.c.i64_load_unaligned(0).local_set(m.kw);
        self.c.else_().local_get(n).i64_const(4).raw(enc::I64_GE_U).if_();
        self.c.local_get(p).i64_load32_u(0);
        end(&mut self.c, 4);
        self.c.i64_load32_u(0).i64_const(32).raw(enc::I64_SHL).raw(enc::I64_OR).local_set(m.kw);
        self.c.else_().local_get(n).i64_eqz().i32_eqz().if_();
        self.c.local_get(p).i64_load8_u(0);
        self.c.local_get(p).local_get(n).i64_const(1).raw(enc::I64_SHR_U).raw(enc::I32_WRAP_I64).i32_add().i64_load8_u(0).i64_const(8).raw(enc::I64_SHL).raw(enc::I64_OR);
        end(&mut self.c, 1);
        self.c.i64_load8_u(0).i64_const(16).raw(enc::I64_SHL).raw(enc::I64_OR).local_set(m.kw);
        self.c.end().end().end();
        self.c.local_get(m.a).local_get(m.kw).raw(enc::I64_XOR).local_get(m.key);
        self.fold();
        self.c.i64_const(LOW).raw(enc::I64_AND).local_set(m.res);
    }

    /// `HostInvoke` `native_id(args)` as `op` in place, the host call its
    /// slow path; its word goes to `dest`.
    pub(super) fn map_op(&mut self, op: MapOp, dest: ValueId, native_id: u16, layout: u8, args: &[ValueId], site: u64) {
        let m = self.map_locals();
        if let MapOp::Combine = op {
            self.word_into(args[0], m.a);
            self.word_into(args[1], m.kw);
            self.ctx();
            self.c.i64_load(self.env.hash_seed).local_set(m.key);
            self.c.local_get(m.a).local_get(m.key).raw(enc::I64_XOR).i64_const(MIX_K as i64).raw(enc::I64_XOR);
            self.c.local_get(m.kw).local_get(m.key).i64_const(32).raw(enc::I64_ROTL).i64_const(COMBINE_K as i64).raw(enc::I64_XOR).raw(enc::I64_XOR);
            self.fold();
            self.c.i64_const(i64::from(COMBINE_SHIFT)).raw(enc::I64_SHR_U);
            self.set(dest);
            return;
        }
        // block $done { block $slow { fast path } slow path }
        self.open();
        self.open();
        // Depths from the fast path's top: `$slow` 0, `$done` 1.
        match op {
            MapOp::Combine => unreachable!("lowered above"),
            MapOp::StrHash => self.str_hash(args[0], m),
            MapOp::Len => {
                self.word_into(args[0], m.ix);
                self.table_words(m.ix, 0, m);
                self.c.local_get(m.p).i64_load(16).local_set(m.res).br(1);
            }
            MapOp::Live => {
                self.word_into(args[0], m.ix);
                self.word_into(args[1], m.s);
                self.table_words(m.ix, 0, m);
                // Slot `s`'s word in the tail: its cell, live while in `0..cap`.
                self.c.i64_const(0).local_set(m.res);
                self.c.local_get(m.mask).i64_const(1 + HEADER as i64).raw(enc::I64_ADD).local_get(m.s).raw(enc::I64_ADD).local_tee(m.c);
                self.c.local_get(m.len).raw(enc::I64_LT_U).local_get(m.s).i64_const(0).raw(enc::I64_GE_S).raw(enc::I32_AND).if_();
                self.word_at(m.p, m.c);
                self.c.i64_load(0).local_get(m.mask).i64_const(1).raw(enc::I64_ADD).raw(enc::I64_LT_U).raw(enc::I64_EXTEND_I32_U).local_set(m.res);
                self.c.end().br(1);
            }
            MapOp::Probe => {
                self.word_into(args[0], m.ix);
                self.word_into(args[1], m.kw);
                // A probe resuming past a candidate is the native's.
                self.get(args[2]);
                self.c.i64_const(0).raw(enc::I64_GE_S).br_if(0);
                self.table_words(m.ix, 0, m);
                self.home(m.kw, m);
                self.c.i64_const(0).local_set(m.seen);
                self.open_loop();
                // Depths: loop 0, `$slow` 1, `$done` 2. Every cell seen: the
                // native's answer.
                self.c.local_get(m.seen).local_get(m.mask).raw(enc::I64_GT_U).br_if(1);
                self.cell_at(m.i, m);
                self.c.i64_load(CELLS_AT).local_tee(m.c).i64_eqz().if_();
                self.c.i64_const(-1).local_set(m.res).br(3).end();
                // A live cell (not a tombstone) with the key's tag: its slot.
                self.c.local_get(m.c).i64_const(TOMB_REF as i64).raw(enc::I64_AND).local_tee(m.s).i64_const(TOMB_REF as i64).raw(enc::I64_NE);
                self.c.local_get(m.c).i64_const(32).raw(enc::I64_SHR_U).local_get(m.tag).raw(enc::I64_EQ).raw(enc::I32_AND).if_();
                self.c.local_get(m.s).i64_const(1).raw(enc::I64_SUB).local_set(m.res).br(3).end();
                self.c.local_get(m.i).i64_const(1).raw(enc::I64_ADD).local_get(m.mask).raw(enc::I64_AND).local_set(m.i);
                self.c.local_get(m.seen).i64_const(1).raw(enc::I64_ADD).local_set(m.seen).br(0);
                self.close();
            }
            MapOp::Find { string } | MapOp::Upsert { string } | MapOp::Put { string, .. } => self.map_probe_op(op, string, args, m),
        }
        self.close();
        // The slow path: the host call.
        self.host_call(native_id, layout, args, site);
        self.c.local_get(self.t0).local_set(m.res);
        self.close();
        self.c.local_get(m.res);
        self.set(dest);
        // An upsert's or a put's table may have grown in place: its views
        // (and any other name's of the same storage) are taken again.
        if matches!(op, MapOp::Upsert { .. } | MapOp::Put { .. }) {
            self.drop_views();
        }
    }

    /// `hash_string(s)`: the cached hash, or the bytes hashed here and
    /// cached as `ObjString::hash_code` caches them.
    fn str_hash(&mut self, s: ValueId, m: Locals) {
        let st = self.env.string;
        self.word_into(s, m.k);
        self.c.local_get(m.k).i64_eqz().br_if(0);
        self.in_span(m.k, m.o);
        self.c.i32_eqz().br_if(0);
        self.c.local_get(m.k).raw(enc::I32_WRAP_I64).local_tee(m.o).i32_load8_u(st[string_at::KIND_AT]).i32_const(st[string_at::KIND] as i32).raw(enc::I32_NE).br_if(0);
        let set = st[string_at::HASH_SET_BIT];
        self.c.local_get(m.o).i64_load(st[string_at::HASH_AT]).local_tee(m.kw).i64_const(i64::from(set)).raw(enc::I64_SHR_U).i64_const(1).raw(enc::I64_AND).i64_eqz().if_();
        self.hash_bytes(m.k, m);
        self.c.local_get(m.o).local_get(m.res).i64_const(1i64 << set).raw(enc::I64_OR).i64_store(st[string_at::HASH_AT]);
        self.c.else_().local_get(m.kw).i64_const(LOW).raw(enc::I64_AND).local_set(m.res);
        self.c.end().br(1);
    }

    /// `map_find`, `map_upsert` and `map_put` in place: the probe from the
    /// key's home, comparing candidates as words or strings; an absent key
    /// registered (and, for a put, appended with its value) when that needs
    /// no growth and the storage has room.
    fn map_probe_op(&mut self, op: MapOp, string: bool, args: &[ValueId], m: Locals) {
        let upsert = !matches!(op, MapOp::Find { .. });
        let e = self.env;
        let put = match op {
            MapOp::Put { object, replace, .. } => Some((object, replace)),
            _ => None,
        };
        if put.is_some() {
            // The map object's three fields: the table, the keys and the
            // values, each a word array no other place shares.
            let w = self.l(args[0]);
            self.product_view(w, super::Products::Instances);
            self.c.local_get(self.u1).i32_const(3).raw(enc::I32_LT_U).br_if(0);
            self.c.local_get(self.u0).i64_load(0).local_set(m.ix);
            self.c.local_get(self.u0).i64_load(8).local_set(m.keys);
            self.c.local_get(self.u0).i64_load(16).local_set(m.vals);
            self.word_into(args[1], m.kw);
            self.word_into(args[2], m.k);
            self.word_into(args[3], m.v);
        } else {
            self.word_into(args[0], m.ix);
            self.word_into(args[1], m.keys);
            self.word_into(args[2], m.kw);
            self.word_into(args[3], m.k);
        }
        // `kw` holds the hash until the probe.
        self.table_words(m.ix, 0, m);
        self.array_words(m.keys, m.kp, m.klen, Some(m.kcap), 0, m);
        if put.is_some() {
            self.array_words(m.vals, m.vp, m.vlen, Some(m.vcap), 0, m);
            for a in [m.ix, m.keys, m.vals] {
                self.c.local_get(a).raw(enc::I32_WRAP_I64).i32_load8_u(e.header_flags).i32_const(i32::from(machine::FLAG_SHARED)).raw(enc::I32_AND).br_if(0);
            }
        }
        self.home(m.kw, m);
        self.c.i64_const(0).local_set(m.seen).i64_const(-1).local_set(m.tomb);
        self.open_loop();
        self.open();
        // Depths: `$next` 0, loop 1, `$slow` 2, `$done` 3. A table full of
        // tombstones and keys: the native's answer.
        self.c.local_get(m.seen).local_get(m.mask).raw(enc::I64_GT_U).br_if(2);
        self.cell_at(m.i, m);
        self.c.i64_load(CELLS_AT).local_tee(m.c).i64_eqz().if_();
        // An empty cell: the key is absent. Depths: if 0, `$next` 1, loop
        // 2, `$slow` 3, `$done` 4.
        if upsert {
            self.insert(put, string, m);
        } else {
            self.c.i64_const(-1).local_set(m.res).br(4);
        }
        self.c.end();
        self.c.local_get(m.c).i64_const(TOMB_REF as i64).raw(enc::I64_AND).local_set(m.s);
        if upsert {
            // A tombstone: remember the first, for an insert to reuse.
            self.c.local_get(m.s).i64_const(TOMB_REF as i64).raw(enc::I64_EQ).if_();
            self.c.local_get(m.i).local_get(m.tomb).local_get(m.tomb).i64_const(0).raw(enc::I64_LT_S).raw(enc::SELECT).local_set(m.tomb).br(1);
            self.c.end();
        }
        // A find needs no tombstone test: a tombstone's `ref - 1` is past
        // any keys `Vec` a table numbers.
        self.c.local_get(m.s).i64_const(1).raw(enc::I64_SUB).local_set(m.s);
        self.c.local_get(m.c).i64_const(32).raw(enc::I64_SHR_U).local_get(m.tag).raw(enc::I64_NE).br_if(0);
        self.c.local_get(m.s).local_get(m.klen).raw(enc::I64_GE_U).br_if(0);
        self.word_at(m.kp, m.s);
        self.c.i64_load(0).local_tee(m.kw).local_get(m.k).raw(enc::I64_NE);
        if string {
            self.c.if_();
            self.c.local_get(m.kw).local_get(m.k).call(self.env.helper("coil_native_map_str_eq")).i64_eqz().br_if(1);
            self.c.end();
        } else {
            self.c.br_if(0);
        }
        // A hit: slot `s`. Depths: `$next` 0, loop 1, `$slow` 2, `$done` 3.
        if let Some((object, true)) = put {
            // A found key's value replaced in place, as `StoreIndex` stores
            // it: the new word gains an owner, the old loses one.
            self.c.local_get(m.s).local_get(m.vlen).raw(enc::I64_GE_U).br_if(2);
            self.word_at(m.vp, m.s);
            self.c.i64_load(0).local_set(m.old);
            self.word_at(m.vp, m.s);
            self.c.local_get(m.v).i64_store(0);
            let plan = machine::map_table::PutPlan::replace(object);
            if plan.take_value() {
                self.rc_inline(m.v, false);
            }
            if plan.drop_value() {
                self.rc_inline(m.old, true);
            }
            if machine::map_table::PUT_ROUTE_CHECK {
                self.ctx();
                self.c.i64_const(plan.probe());
                self.call_helper("coil_native_probe");
                self.c.drop_();
            }
        }
        self.c.local_get(m.s).local_set(m.res).br(3);
        self.close();
        self.c.local_get(m.i).i64_const(1).raw(enc::I64_ADD).local_get(m.mask).raw(enc::I64_AND).local_set(m.i);
        self.c.local_get(m.seen).i64_const(1).raw(enc::I64_ADD).local_set(m.seen).br(0);
        self.close();
    }

    /// The absent key's insert, inside the probe's empty-cell `if`
    /// (depths: if 0, `$next` 1, loop 2, `$slow` 3, `$done` 4): slot `n`
    /// (the slot count) registered in the first tombstone or this empty
    /// cell, as `map_table::add` does, when that needs no growth and the
    /// storage has room for the slot's word; for a put, the key and the
    /// value appended too. Else the native.
    fn insert(&mut self, put: Option<(bool, bool)>, string: bool, m: Locals) {
        let e = self.env;
        let l = |i: usize| e.layout[i];
        // `kcap` holds the slot count `n` from here.
        let n = m.kcap;
        if put.is_some() {
            // Both `Vec`s with room, and as long as the table's slots.
            self.c.local_get(m.klen).local_get(m.kcap).raw(enc::I64_GE_U).br_if(3);
            self.c.local_get(m.vlen).local_get(m.vcap).raw(enc::I64_GE_U).br_if(3);
        }
        // Growth due (`2 * (used + 1) > cells`), or no room: the native.
        self.c.local_get(m.p).i64_load(8).i64_const(1).raw(enc::I64_ADD).i64_const(i64::from(machine::map_table::LOAD_SHIFT)).raw(enc::I64_SHL);
        self.c.local_get(m.mask).i64_const(1).raw(enc::I64_ADD).raw(enc::I64_GT_U).br_if(3);
        self.c.local_get(m.len).local_get(m.room).raw(enc::I64_GE_U).br_if(3);
        self.c.local_get(m.len).local_get(m.mask).i64_const(1 + HEADER as i64).raw(enc::I64_ADD).raw(enc::I64_SUB).local_set(n);
        if put.is_some() {
            self.c.local_get(m.klen).local_get(n).raw(enc::I64_NE).br_if(3);
            self.c.local_get(m.vlen).local_get(n).raw(enc::I64_NE).br_if(3);
        }
        // The cell `tag << 32 | (n + 1)`; `n + 1` under `TOMB_REF`, or the
        // native's answer.
        self.c.local_get(n).i64_const(1).raw(enc::I64_ADD).i64_const(TOMB_REF as i64).raw(enc::I64_GE_U).br_if(3);
        // `s`: the cell taken, the first tombstone when there is one.
        self.c.local_get(m.tomb).local_get(m.i).local_get(m.tomb).i64_const(0).raw(enc::I64_GE_S).raw(enc::SELECT).local_set(m.s);
        self.cell_at(m.s, m);
        self.c.local_get(m.tag).i64_const(32).raw(enc::I64_SHL).local_get(n).i64_const(1).raw(enc::I64_ADD).raw(enc::I64_OR).i64_store(CELLS_AT);
        // A tombstone reused keeps the count of cells in use.
        self.c.local_get(m.p).local_get(m.p).i64_load(8).local_get(m.tomb).i64_const(0).raw(enc::I64_LT_S).raw(enc::I64_EXTEND_I32_U).raw(enc::I64_ADD).i64_store(8);
        self.c.local_get(m.p).local_get(m.p).i64_load(16).i64_const(1).raw(enc::I64_ADD).i64_store(16);
        self.word_at(m.p, m.len);
        self.c.local_get(m.s).i64_store(0);
        self.c.local_get(m.ix).raw(enc::I32_WRAP_I64).local_get(m.len).raw(enc::I32_WRAP_I64).i32_const(1).i32_add().i32_store(l(lay::A_LEN_AT));
        if let Some((object, _)) = put {
            // The key and the value appended, as `ArrayPush` appends: each
            // gains an owner when it may name one.
            let plan = machine::map_table::PutPlan::append(string, object);
            for (a, ap, alen, w, counted) in [(m.keys, m.kp, m.klen, m.k, plan.take_key()), (m.vals, m.vp, m.vlen, m.v, plan.take_value())] {
                self.word_at(ap, alen);
                self.c.local_get(w).i64_store(0);
                self.c.local_get(a).raw(enc::I32_WRAP_I64).local_tee(m.o).local_get(alen).raw(enc::I32_WRAP_I64).i32_const(1).i32_add().i32_store(l(lay::A_LEN_AT));
                self.c.local_get(m.o).i32_const(1).i32_store8(l(lay::A_REFS_AT));
                if counted {
                    self.rc_inline(w, false);
                }
            }
            if machine::map_table::PUT_ROUTE_CHECK {
                self.ctx();
                self.c.i64_const(plan.probe() + 8).i64_const(plan.probe());
                self.c.local_get(m.tomb).i64_const(0).raw(enc::I64_GE_S).raw(enc::SELECT);
                self.call_helper("coil_native_probe");
                self.c.drop_();
            }
        }
        self.c.i64_const(-1).local_get(n).raw(enc::I64_SUB).local_set(m.res).br(4);
    }

    /// `HostInvoke native_id(args)` through the runtime, its word in `t0`:
    /// straight to the native's function when the runtime names one
    /// ([`super::Env::direct`]), else `coil_native_host`.
    pub(super) fn host_call(&mut self, native_id: u16, layout: u8, args: &[ValueId], site: u64) {
        let ws: Vec<_> = args.iter().map(|a| Some(*a)).collect();
        if let Some(&func) = self.env.direct.get(&native_id) {
            // `(heap, words, count) -> word`: no bail, no park, no count.
            let heap = self.env.ctx_heap;
            self.ctx();
            self.c.i32_load(heap).i32_eqz().i32_eqz();
            self.open_if();
            self.ctx();
            self.c.i32_load(heap);
            let bytes = self.words(&ws, &[]);
            self.c.i32_const(args.len() as i32).call(func).local_set(self.t0);
            self.release(bytes);
            self.drop_views();
            self.c.else_();
        }
        self.env.hosts.borrow_mut().insert(native_id);
        self.ctx();
        self.c.i64_const(i64::from(native_id)).i64_const(i64::from(layout));
        let bytes = self.words(&ws, &[]);
        self.c.i64_const(args.len() as i64);
        self.push_call(site);
        self.call_helper("coil_native_host");
        self.pop_call();
        self.c.local_set(self.t0);
        self.release(bytes);
        self.check(site);
        if self.env.direct.contains_key(&native_id) {
            self.close();
        }
    }
}

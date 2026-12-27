//! Versioned code archive format.
//!
//! `ArchivedProgram::version` is a packed `major.minor` (`u16` each in a `u32`):
//! - **same major**, archive minor ≤ runtime minor → loadable (older archives on newer minor runtimes)
//! - **different major** → never loadable either direction
//! - archive minor **greater** than runtime minor → rejected (needs newer opcodes/layout)
//!
//! Early development uses major `0`. Additive append-only code changes bump the
//! minor; incompatible ABI/layout changes bump the major (and reset minor).

use rkyv::{Archive, Deserialize, Serialize};

use crate::debug::{DebugLine, ProgramDebug, SpanLoc};

/// Archive ABI major. Bump (and reset minor to 0) on incompatible layout/opcode changes.
pub const ARCHIVE_MAJOR: u16 = 11;

/// Archive minor. Bump on an additive change to the format.
pub const ARCHIVE_MINOR: u16 = 0;

/// Packed `ARCHIVE_MAJOR.ARCHIVE_MINOR` stamped into new archives.
pub const ARCHIVE_VERSION: u32 = pack_archive_version(ARCHIVE_MAJOR, ARCHIVE_MINOR);

/// Pack major/minor into the `u32` stored in archives and package trailers.
pub const fn pack_archive_version(major: u16, minor: u16) -> u32 {
    ((major as u32) << 16) | (minor as u32)
}

/// High 16 bits of a packed archive version.
pub const fn archive_major(version: u32) -> u16 {
    (version >> 16) as u16
}

/// Low 16 bits of a packed archive version.
pub const fn archive_minor(version: u32) -> u16 {
    (version & 0xffff) as u16
}

/// Whether `archive` can run on a runtime stamped with `runtime`.
///
/// Requires equal majors and `archive` minor ≤ `runtime` minor.
pub const fn archive_version_compatible(archive: u32, runtime: u32) -> bool {
    archive_major(archive) == archive_major(runtime)
        && archive_minor(archive) <= archive_minor(runtime)
}

/// Human-readable `major.minor` for diagnostics.
pub fn format_archive_version(version: u32) -> String {
    format!("{}.{}", archive_major(version), archive_minor(version))
}

/// A heap word whose static type says nothing (generic, boxed, unresolved):
/// the GC resolves it through the slab.
pub const WORD_UNKNOWN: u8 = 0;
/// A number, bool or scalar enum: never a heap reference.
pub const WORD_SCALAR: u8 = 1;
/// `0` or a heap object address, possibly with bit 0 set (`Result` niche).
pub const WORD_POINTER: u8 = 2;
/// Array element kind only (`MakeArrayK`): every element is
/// a `byte` or `bool`, so the runtime may store the array one byte per
/// element. Runtimes that predate it ignore the stamp (elements stay words).
pub const WORD_BYTE: u8 = 3;

/// Array element kind only (`MakeArrayK`, archive 8.39): every element is
/// a `float32`, so the runtime may store the array one `f32` per element.
/// It does not fit the two bits of a [`PackedKinds`] word: only an
/// array's own kind carries it. Runtimes that predate it read the low two
/// bits, [`WORD_SCALAR`], and keep the elements as words.
pub const WORD_F32: u8 = 5;
const _: () = assert!(WORD_F32 & 3 == WORD_SCALAR);

/// Class slot kind only ([`ClassWordKinds`]): the first word of a flat
/// two-word field whose payload is a heap pointer under some tags and a
/// scalar under the rest (`Result<int, string>`). The row's trailer names
/// the slot holding its tag and the tags that make it a pointer
/// ([`class_slot_kinds`]). Runtimes that predate it treat the word as
/// [`WORD_UNKNOWN`] and the trailer as kinds of slots that do not exist.
pub const WORD_TAGGED: u8 = 4;

/// Bytes of one [`WORD_TAGGED`] trailer entry: the tag slot (`u16` LE),
/// then the pointer-tag mask (`u64` LE, bit `t` for tag `t`).
pub const TAGGED_ENTRY_BYTES: usize = 10;

/// Append the trailer entry of a [`WORD_TAGGED`] slot to a class row.
pub fn push_tagged_entry(kinds: &mut Vec<u8>, tag_slot: u16, pointer_tags: u64) {
    kinds.extend_from_slice(&tag_slot.to_le_bytes());
    kinds.extend_from_slice(&pointer_tags.to_le_bytes());
}

/// The kind of each of an instance's `slots` under its class row `kinds`,
/// with every [`WORD_TAGGED`] slot resolved by its current tag to
/// [`WORD_POINTER`] or [`WORD_SCALAR`]. A slot the row leaves unknown (a
/// generic field) or that is past the row takes its kind from the
/// instance's own packed kinds `own` (its type arguments', recorded where
/// it was made). A tagged slot whose entry is missing or names a slot out
/// of range is [`WORD_UNKNOWN`].
pub fn class_slot_kinds<'a>(kinds: &'a [u8], own: PackedKinds, slots: &'a [crate::Value]) -> impl Iterator<Item = u8> + 'a {
    let mut walk = ClassSlotKinds::new(kinds, slots.len()).with_own(own);
    (0..slots.len()).map(move |_| walk.next_kind(slots))
}

/// [`class_slot_kinds`] one slot at a time. Each step reads the slots only
/// for the tag it needs, so a walk may rewrite the slots it has passed
/// between steps (a tag slot is a scalar, which such a walk leaves alone).
pub struct ClassSlotKinds<'a> {
    kinds: &'a [u8],
    entries: std::slice::Iter<'a, [u8; TAGGED_ENTRY_BYTES]>,
    own: PackedKinds,
    next: usize,
}

impl<'a> ClassSlotKinds<'a> {
    /// The walk over an instance of `n` slots under class row `kinds`.
    #[inline]
    pub fn new(kinds: &'a [u8], n: usize) -> Self {
        let entries = kinds.get(n..).unwrap_or_default().as_chunks::<TAGGED_ENTRY_BYTES>().0.iter();
        Self { kinds, entries, own: 0, next: 0 }
    }

    /// The walk with the instance's own packed kinds for the slots its row
    /// leaves unknown ([`class_slot_kinds`]).
    #[inline]
    pub fn with_own(mut self, own: PackedKinds) -> Self {
        self.own = own;
        self
    }

    /// The kind of the next slot, its tag (if it has one) read from `slots`.
    #[inline]
    pub fn next_kind(&mut self, slots: &[crate::Value]) -> u8 {
        let i = self.next;
        self.next += 1;
        match self.kinds.get(i).copied() {
            Some(WORD_TAGGED) => self
                .entries
                .next()
                .and_then(|e| {
                    let slot = usize::from(u16::from_le_bytes([e[0], e[1]]));
                    let mask = u64::from_le_bytes(e[2..10].try_into().ok()?);
                    let tag = slots.get(slot)?.bits();
                    Some(if tag < 64 && mask >> tag & 1 == 1 { WORD_POINTER } else { WORD_SCALAR })
                })
                .unwrap_or(WORD_UNKNOWN),
            Some(WORD_UNKNOWN) | None => packed_word_kind(self.own, i),
            Some(kind) => kind,
        }
    }
}

/// A call through a function value of an open type (a `forall` parameter,
/// a local bound from a generic function) passes, as its last dictionary
/// word, one bit per type variable of that type in order of first
/// appearance, and their count at this bit. Bit 63 is clear: an entry's
/// own `kinds` word has its top bit set (its sentinel).
pub const KINDS_CALL_COUNT_SHIFT: u32 = 56;

/// The tag of a [`kinds_from_call`] word: bit 62 set, bit 63 clear, so it
/// is neither an entry's `kinds` word nor a heap address.
const KINDS_FROM_CALL_TAG: u64 = 1 << 62;

/// A generic function value's captured word (`MakePolyFnCapture`) after
/// its `kinds` word (#2506, #2621): set bit `to` of that word when the
/// call's word has bit `from` and counts `n` type variables. The runtime
/// (`machine::apply`) applies it and passes no word for it.
pub const fn kinds_from_call(n: u32, to: u32, from: u32) -> u64 {
    KINDS_FROM_CALL_TAG | (n as u64) << 12 | (to as u64) << 6 | from as u64
}

/// `(n, to, from)` of a [`kinds_from_call`] word.
pub const fn kinds_from_call_parts(word: u64) -> Option<(u32, u32, u32)> {
    if word & !0x3_FFFF != KINDS_FROM_CALL_TAG {
        return None;
    }
    Some(((word >> 12) as u32 & 0x3F, (word >> 6) as u32 & 0x3F, word as u32 & 0x3F))
}

/// The tag of a [`dict_from_call`] word: bits 61 and 62 set, bit 63 clear.
const DICT_FROM_CALL_TAG: u64 = 3 << 61;

/// A generic function value's captured dictionary slot (`MakePolyFnCapture`)
/// the call fills (#2636): the call's dictionary `j`. A call through a
/// function value of an open type passes its type's constraints'
/// dictionaries in the order its `kinds` bits follow, so the value names
/// the one each of its function's constraints is.
pub const fn dict_from_call(j: u32) -> u64 {
    DICT_FROM_CALL_TAG | j as u64
}

/// `j` of a [`dict_from_call`] word.
pub const fn dict_from_call_parts(word: u64) -> Option<u32> {
    if word & !0xFFFF != DICT_FROM_CALL_TAG {
        return None;
    }
    Some(word as u32 & 0xFFFF)
}

/// The tag of a product object: an enum object with no variant, which is
/// how the runtime keeps a tuple (and `()`, its empty one). No enum has
/// this many variants.
pub const PRODUCT_TAG: u32 = u32::MAX;

/// Packed word kinds: 2 bits per word ([`packed_word_kind`]), for the
/// first [`PACKED_KIND_WORDS`] words of a payload.
pub type PackedKinds = u32;

/// Words whose kinds a [`PackedKinds`] records (2 bits each, all 32).
/// Later words of a wider payload are unknown. A snapshot keeps an enum's
/// in its header's 24-bit `aux` field and the top byte beside its type id,
/// an instance's first 12 only.
pub const PACKED_KIND_WORDS: usize = 16;

/// The words past the first a generator's yield carries in the running
/// thread's yield area (MIR `YieldWord` / `ResumeWord`): a yielded tuple
/// of up to [`PACKED_KIND_WORDS`] items goes as its words.
pub const YIELD_MORE_WORDS: usize = PACKED_KIND_WORDS - 1;

/// Kind of word `i` in packed kinds (see [`PACKED_KIND_WORDS`]).
#[inline]
pub const fn packed_word_kind(kinds: PackedKinds, i: usize) -> u8 {
    if i < PACKED_KIND_WORDS {
        ((kinds >> (2 * i)) & 3) as u8
    } else {
        WORD_UNKNOWN
    }
}

/// Pack per-word kinds (first [`PACKED_KIND_WORDS`]).
pub fn pack_word_kinds(kinds: impl IntoIterator<Item = u8>) -> PackedKinds {
    kinds
        .into_iter()
        .take(PACKED_KIND_WORDS)
        .enumerate()
        .fold(0, |acc, (i, k)| acc | (PackedKinds::from(k & 3) << (2 * i)))
}

/// The nesting of a wide lane element's tuple (`MirLaneShape` and a lane
/// helper's `payload_mask` / `unit_mask` words of a wide element): its
/// tuples' arities and its leaves in preorder ([`lane_nest_unpack`]), two
/// bits a symbol from bit 0 of the first word on: `1` opens a tuple, `2`
/// is a leaf, `3` closes a tuple, `0` ends. The outer tuple is not
/// written, so `0` (both words) is a flat tuple, the one shape a wide
/// element had before archive 8.20. Sixteen leaves in fourteen
/// nested tuples take 44 symbols, within the 64 of two words.
pub fn lane_nest_pack(nest: &[u8]) -> Option<(u64, u64)> {
    fn walk(nest: &[u8], at: &mut usize, out: &mut Vec<u8>) -> Option<()> {
        let n = *nest.get(*at)?;
        *at += 1;
        for _ in 0..n {
            if *nest.get(*at)? == 0 {
                out.push(2);
                *at += 1;
            } else {
                out.push(1);
                walk(nest, at, out)?;
                out.push(3);
            }
        }
        Some(())
    }
    let mut syms = Vec::new();
    let mut at = 0;
    walk(nest, &mut at, &mut syms)?;
    if at != nest.len() || syms.len() > 64 {
        return None;
    }
    if !syms.contains(&1) {
        return Some((0, 0));
    }
    let mut w = [0u64; 2];
    for (i, &s) in syms.iter().enumerate() {
        w[i / 32] |= u64::from(s) << (2 * (i % 32));
    }
    Some((w[0], w[1]))
}

/// The preorder nesting ([`lane_nest_pack`]) of a wide element of `k`
/// words from its two nest words: each tuple's arity and `0` for a leaf,
/// the outer tuple first. `None` if the words do not describe `k` leaves.
pub fn lane_nest_unpack(lo: u64, hi: u64, k: usize) -> Option<Vec<u8>> {
    if lo == 0 && hi == 0 {
        let mut nest = vec![u8::try_from(k).ok()?];
        nest.resize(k + 1, 0);
        return Some(nest);
    }
    let sym = |i: usize| ((if i < 32 { lo } else { hi }) >> (2 * (i % 32))) & 3;
    // Each open tuple's index in `nest`, to count its items.
    let mut nest = vec![0u8];
    let mut open = vec![0usize];
    let mut leaves = 0;
    for i in 0..64 {
        let s = sym(i);
        if s == 0 {
            break;
        }
        let top = *open.last()?;
        if s == 3 {
            if open.len() == 1 {
                return None;
            }
            open.pop();
            continue;
        }
        nest[top] = nest[top].checked_add(1)?;
        if s == 1 {
            open.push(nest.len());
            nest.push(0);
        } else {
            nest.push(0);
            leaves += 1;
        }
    }
    (open.len() == 1 && leaves == k).then_some(nest)
}

/// Word kinds of a class's typed fields, in slot order (minor 24+).
#[derive(Clone, Debug, PartialEq, Eq, Archive, Serialize, Deserialize)]
#[rkyv(compare(PartialEq))]
pub struct ClassWordKinds {
    pub type_id: u32,
    /// One of [`WORD_UNKNOWN`] / [`WORD_SCALAR`] / [`WORD_POINTER`] per field.
    pub kinds: Vec<u8>,
}

/// Persisted C struct layout (SysV-style align and trailing pad).
///
/// Computed once at compile and restored on execute. Field `enc` values are
/// [`crate::encode_tag_operand`] integers.
#[derive(Clone, Debug, PartialEq, Eq, Archive, Serialize, Deserialize)]
#[rkyv(compare(PartialEq))]
pub struct CStructLayout {
    pub name: String,
    /// `(field name, encoded FFI tag operand)`.
    pub fields: Vec<(String, u32)>,
    /// Byte offset of each field (same length as `fields`).
    pub offsets: Vec<u32>,
    pub size: u32,
    pub align: u32,
}

impl CStructLayout {
    /// The layout as the runtime written in Coil reads it (`rt.coil`,
    /// `ffi_layout`): the size, the count of fields, then each field's tag,
    /// aux, offset and slot in the record, which keeps its fields by name.
    pub fn runtime_row(&self) -> Vec<u64> {
        let mut names: Vec<&str> = self.fields.iter().map(|(n, _)| n.as_str()).collect();
        names.sort_unstable();
        let mut row = vec![u64::from(self.size), self.fields.len() as u64];
        for ((name, enc), &off) in self.fields.iter().zip(&self.offsets) {
            let (tag, aux) = crate::decode_tag_operand(*enc);
            let slot = names.binary_search(&name.as_str()).expect("a field of the struct");
            row.extend([u64::from(tag), u64::from(aux), u64::from(off), slot as u64]);
        }
        row
    }
}

fn align_up(n: u32, align: u32) -> u32 {
    if align <= 1 {
        n
    } else {
        n.div_ceil(align) * align
    }
}

/// The size in bytes of a C pointer on the target this code runs on: the
/// pointer width layouts take unless a caller names a target's.
pub const HOST_PTR_BYTES: u32 = std::mem::size_of::<*const ()>() as u32;

fn c_scalar_size_align(tag: u32, ptr: u32) -> Option<(u32, u32)> {
    use crate::ffi::tag as t;
    match tag {
        x if x == t::BOOL || x == t::INT8 || x == t::UINT8 => Some((1, 1)),
        x if x == t::INT16 || x == t::UINT16 => Some((2, 2)),
        x if x == t::INT32 || x == t::UINT32 || x == t::FLOAT32 => Some((4, 4)),
        // 64-bit numbers keep 8-byte alignment on wasm32 too.
        x if x == t::INT || x == t::UINT64 || x == t::FLOAT => Some((8, 8)),
        // A C pointer takes the target's width: 4 bytes on wasm32.
        x if x == t::PTR
            || x == t::STRING
            || x == t::CALLBACK
            || crate::ffi::is_lend_field(x) =>
        {
            Some((ptr, ptr))
        }
        _ => None,
    }
}

fn field_size_align(enc: u32, prior: &[CStructLayout], ptr: u32) -> Result<(u32, u32), String> {
    let (tag, aux) = crate::ffi::decode_tag_operand(enc);
    if tag == crate::ffi::tag::STRUCT {
        let nested = prior
            .get(aux as usize)
            .ok_or_else(|| format!("unknown nested struct layout id {aux}"))?;
        return Ok((nested.size, nested.align));
    }
    if tag == crate::ffi::tag::ARRAY {
        let (elem, len) = crate::ffi::decode_array_aux(aux);
        let (size, align) = c_scalar_size_align(elem, ptr)
            .filter(|_| crate::ffi::is_c_array_elem(elem))
            .ok_or_else(|| format!("FFI tag {elem} cannot be a C array element"))?;
        return Ok((size * len, align));
    }
    c_scalar_size_align(tag, ptr).ok_or_else(|| format!("FFI tag {tag} cannot be a C struct field"))
}

/// Compute C align/pad for `fields` against already-computed `prior` layouts,
/// for the target this code runs on.
pub fn compute_c_struct_layout(
    name: String,
    fields: Vec<(String, u32)>,
    prior: &[CStructLayout],
) -> Result<CStructLayout, String> {
    compute_c_struct_layout_for(name, fields, prior, HOST_PTR_BYTES)
}

/// [`compute_c_struct_layout`] for a target whose C pointers are
/// `ptr_bytes` wide (4 on wasm32, 8 on the 64-bit targets).
pub fn compute_c_struct_layout_for(
    name: String,
    fields: Vec<(String, u32)>,
    prior: &[CStructLayout],
    ptr_bytes: u32,
) -> Result<CStructLayout, String> {
    let mut offsets = Vec::with_capacity(fields.len());
    let mut off = 0u32;
    let mut max_align = 1u32;
    for (_, enc) in &fields {
        let (sz, al) = field_size_align(*enc, prior, ptr_bytes)?;
        max_align = max_align.max(al);
        off = align_up(off, al);
        offsets.push(off);
        off += sz;
    }
    let size = align_up(off, max_align);
    Ok(CStructLayout {
        name,
        fields,
        offsets,
        size,
        align: max_align,
    })
}

/// The scalar fields of layout `id`, nested structs and C arrays flattened, as
/// `(byte offset, FFI tag)` in offset order: what a C calling convention
/// sees when it passes the struct by value. `None` for an unknown id.
pub fn flat_c_struct_fields(layouts: &[CStructLayout], id: u32) -> Option<Vec<(u32, u32)>> {
    fn walk(layouts: &[CStructLayout], id: u32, base: u32, out: &mut Vec<(u32, u32)>, depth: u32) -> Option<()> {
        let layout = layouts.get(id as usize)?;
        if depth > 64 {
            return None;
        }
        for ((_, enc), &off) in layout.fields.iter().zip(&layout.offsets) {
            let (tag, aux) = crate::ffi::decode_tag_operand(*enc);
            if tag == crate::ffi::tag::STRUCT {
                walk(layouts, aux, base + off, out, depth + 1)?;
            } else if tag == crate::ffi::tag::ARRAY {
                // A C array passes as its elements, one field each.
                let (elem, len) = crate::ffi::decode_array_aux(aux);
                let (size, _) = c_scalar_size_align(elem, HOST_PTR_BYTES)?;
                out.extend((0..len).map(|i| (base + off + i * size, elem)));
            } else {
                out.push((base + off, tag));
            }
        }
        Some(())
    }
    let mut out = Vec::new();
    walk(layouts, id, 0, &mut out, 0)?;
    out.sort_by_key(|&(off, _)| off);
    Some(out)
}

/// Compute layouts for a sequence of `extern struct` defs (declaration
/// order), for the target this code runs on.
pub fn compute_c_struct_layouts(
    defs: impl IntoIterator<Item = (String, Vec<(String, u32)>)>,
) -> Result<Vec<CStructLayout>, String> {
    compute_c_struct_layouts_for(defs, HOST_PTR_BYTES)
}

/// [`compute_c_struct_layouts`] for a target whose C pointers are
/// `ptr_bytes` wide.
pub fn compute_c_struct_layouts_for(
    defs: impl IntoIterator<Item = (String, Vec<(String, u32)>)>,
    ptr_bytes: u32,
) -> Result<Vec<CStructLayout>, String> {
    let mut out = Vec::new();
    for (name, fields) in defs {
        let layout = compute_c_struct_layout_for(name, fields, &out, ptr_bytes)?;
        out.push(layout);
    }
    Ok(out)
}

/// Serialized program with constant pool and code.
#[derive(Clone, PartialEq, Eq, Archive, Serialize, Deserialize)]
#[rkyv(compare(PartialEq))]
pub struct ArchivedProgram {
    /// Packed `major.minor` (`pack_archive_version`); see module docs.
    pub version: u32,
    /// Number of global static slots.
    pub static_slot_count: u32,
    /// The snapshots startup restores.
    pub constants: Vec<u64>,
    /// Interned program string literals: `MirInst::String` indexes this table.
    pub strings: Vec<String>,
    /// Paths in stable order (project-relative when compiled from disk).
    pub source_files: Vec<String>,
    /// Each location the bodies use, sorted (the spans: the inline scopes
    /// are in the MIR section, `common::section_inline_scopes`).
    pub debug_locs: Vec<SpanLoc>,
    /// Line and column of each of [`Self::debug_locs`].
    pub debug_lines: Vec<DebugLine>,
    /// Function names by entry, for panic backtraces.
    pub fn_symbols: Vec<crate::debug::FnDebugSym>,
    /// `extern struct` C layouts (align/pad), restored on packaged / `.ccoil` execute.
    pub struct_layouts: Vec<CStructLayout>,
    /// Per-class field word kinds; empty keeps fields ambiguous.
    pub class_word_kinds: Vec<ClassWordKinds>,
    /// Per static slot word kind (`WORD_*`); empty keeps statics ambiguous.
    pub static_word_kinds: Vec<u8>,
    /// What runs before `main`, in order.
    pub startup: Vec<crate::StartupOp>,
    /// `main`'s body, when the program has one.
    pub main: Option<u32>,
    /// Every body's typed MIR. The bytes are `compiler::native_mir::archive`'s
    /// format, opaque to this crate.
    pub native_mir: Vec<u8>,
    /// The program's `extern fn`s, for a host that loads the archive and
    /// calls them (docs/internals/embedding.md, phase 4).
    pub exports: Vec<ArchivedExport>,
    /// Each function's named locals, for a native debugger
    /// (`crate::ProgramDebug::fn_locals`).
    pub fn_locals: Vec<crate::debug::FnDebugLocals>,
    /// The memory strategy the bodies were compiled for
    /// ([`crate::MemoryStrategy::code`]); the runtime runs them under it.
    pub memory: u8,
    pub memory_options: crate::MemoryOptions,
    /// Selected Coil type. The entry module has an empty namespace.
    pub strategy_type: String,
    /// A program with `extern fn`s: its code and its runtime's, compiled for
    /// a host application on the compiling system to load
    /// (docs/internals/embedding.md, phase 4). The bytes are
    /// `coil_native::coil_image`'s, opaque to this crate. Empty: none.
    pub host_code: Vec<u8>,
    /// Each C function the program's `extern` blocks declare: its library's
    /// name in the program, then its symbol.
    pub externs: Vec<(String, String)>,
    /// The hooks the strategy [`Self::strategy_type`] brings, by the
    /// qualified names of the ones they replace. Empty: the built-in ones.
    pub strategy_hooks: Vec<String>,
}

/// An `extern fn` as an archive keeps it ([`crate::ExportedFn`]).
#[derive(Clone, Debug, PartialEq, Eq, Archive, Serialize, Deserialize)]
#[rkyv(compare(PartialEq))]
pub struct ArchivedExport {
    /// Its C name.
    pub symbol: String,
    /// Its function table key.
    pub function: String,
    /// Its [`crate::ExportSig`] word.
    pub sig: u64,
    /// Its structs' layout ids ([`crate::ExportSig::struct_ids`]).
    pub struct_ids: Vec<u32>,
}

impl ArchivedExport {
    pub fn new(x: &crate::ExportedFn) -> Option<Self> {
        Some(Self { symbol: x.symbol.clone(), function: x.function.clone(), sig: x.sig.encode()?, struct_ids: x.sig.struct_ids() })
    }

    /// The export it keeps; `None` for a signature this build cannot read.
    pub fn exported(&self) -> Option<crate::ExportedFn> {
        let sig = crate::ExportSig::decode(self.sig)?.with_struct_ids(&self.struct_ids)?;
        Some(crate::ExportedFn { symbol: self.symbol.clone(), function: self.function.clone(), sig })
    }
}

/// Failed `.ccoil` / embed envelope access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveDecodeError {
    Corrupt,
    Version(u32),
}

impl ArchivedProgram {
    pub fn debug_bundle(&self) -> ProgramDebug {
        ProgramDebug {
            source_files: self.source_files.clone(),
            debug_locs: self.debug_locs.iter().map(|&l| l.into()).collect(),
            fn_symbols: self.fn_symbols.clone(),
            debug_lines: self.debug_lines.clone(),
            inline_scopes: crate::section_inline_scopes(&self.native_mir),
            fn_locals: self.fn_locals.clone(),
        }
    }

    /// Fill the debug sections from `debug` at `level`.
    pub fn set_debug(&mut self, debug: ProgramDebug, level: crate::DebugLevel) {
        let debug = debug.with_level(level);
        self.source_files = debug.source_files;
        self.fn_symbols = debug.fn_symbols;
        self.debug_locs = debug.debug_locs.into_iter().map(SpanLoc::from).collect();
        self.debug_lines = debug.debug_lines;
        self.fn_locals = debug.fn_locals;
    }
}

/// Read a `.ccoil` blob of this runtime's major and a minor it knows.
pub fn decode_archived_program(buffer: &[u8]) -> Result<ArchivedProgram, ArchiveDecodeError> {
    use rkyv::rancor::Error;

    let program = rkyv::access::<ArchivedArchivedProgram, Error>(buffer)
        .ok()
        .and_then(|archived| rkyv::deserialize::<ArchivedProgram, Error>(archived).ok())
        .ok_or(ArchiveDecodeError::Corrupt)?;
    if !archive_version_compatible(program.version, ARCHIVE_VERSION) {
        return Err(ArchiveDecodeError::Version(program.version));
    }
    Ok(program)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_array_fields_lay_out_as_their_elements() {
        use crate::ffi::{encode_array_aux, encode_tag_operand, tag};
        let arr = |elem, len| encode_tag_operand(tag::ARRAY, encode_array_aux(elem, len).unwrap());
        // `struct { uint8_t c[3]; int32_t id; double m[2]; }`
        let fields = vec![("c".into(), arr(tag::UINT8, 3)), ("id".into(), tag::INT32), ("m".into(), arr(tag::FLOAT, 2))];
        let layouts = compute_c_struct_layouts([("S".to_string(), fields)]).unwrap();
        assert_eq!(layouts[0].offsets, vec![0, 4, 8]);
        assert_eq!((layouts[0].size, layouts[0].align), (24, 8));
        let flat = flat_c_struct_fields(&layouts, 0).unwrap();
        assert_eq!(
            flat,
            vec![(0, tag::UINT8), (1, tag::UINT8), (2, tag::UINT8), (4, tag::INT32), (8, tag::FLOAT), (16, tag::FLOAT)]
        );
    }

    #[test]
    fn pointer_fields_take_the_target_width() {
        use crate::ffi::tag;
        // `struct { int32_t tag; const char *name; int32_t *count; double weight; }`
        let fields = || vec![("tag".into(), tag::INT32), ("name".into(), tag::STRING), ("count".into(), tag::PTR), ("weight".into(), tag::FLOAT)];
        let wasm32 = compute_c_struct_layouts_for([("Item".to_string(), fields())], 4).unwrap();
        assert_eq!(wasm32[0].offsets, vec![0, 4, 8, 16]);
        assert_eq!((wasm32[0].size, wasm32[0].align), (24, 8));
        let wide = compute_c_struct_layouts_for([("Item".to_string(), fields())], 8).unwrap();
        assert_eq!(wide[0].offsets, vec![0, 8, 16, 24]);
        assert_eq!((wide[0].size, wide[0].align), (32, 8));
    }

    #[test]
    fn lane_nest_round_trips() {
        // `(int, int, int)`, `((int, int), int)`, `(int, (int, (int, int)), int)`.
        let flat = vec![3, 0, 0, 0];
        assert_eq!(lane_nest_pack(&flat), Some((0, 0)));
        assert_eq!(lane_nest_unpack(0, 0, 3), Some(flat));
        for nest in [vec![2, 2, 0, 0, 0], vec![3, 0, 2, 0, 2, 0, 0, 0]] {
            let k = nest.iter().filter(|&&n| n == 0).count();
            let (lo, hi) = lane_nest_pack(&nest).expect("packs");
            assert_ne!((lo, hi), (0, 0));
            assert_eq!(lane_nest_unpack(lo, hi, k), Some(nest));
        }
        // Sixteen leaves, four `((a, b), (c, d))`: past the first word.
        let mut deep = vec![4];
        for _ in 0..4 {
            deep.extend([2, 2, 0, 0, 2, 0, 0]);
        }
        let (lo, hi) = lane_nest_pack(&deep).expect("packs");
        assert_eq!(lane_nest_unpack(lo, hi, 16), Some(deep));
        assert_eq!(lane_nest_unpack(lo, hi, 15), None);
    }

    #[test]
    fn tagged_slot_resolves_by_its_tag() {
        // Slots: [name, payload, n, tag]; the payload is a pointer under tag 1.
        let mut kinds = vec![WORD_POINTER, WORD_TAGGED, WORD_SCALAR, WORD_SCALAR];
        push_tagged_entry(&mut kinds, 3, 0b10);
        let at = |tag: i64| {
            let slots = [crate::Value::from(0i64), crate::Value::from(8i64), crate::Value::from(1i64), crate::Value::from(tag)];
            class_slot_kinds(&kinds, 0, &slots).collect::<Vec<_>>()
        };
        assert_eq!(at(1), [WORD_POINTER, WORD_POINTER, WORD_SCALAR, WORD_SCALAR]);
        assert_eq!(at(0), [WORD_POINTER, WORD_SCALAR, WORD_SCALAR, WORD_SCALAR]);
        assert_eq!(at(70), [WORD_POINTER, WORD_SCALAR, WORD_SCALAR, WORD_SCALAR]);
        // No trailer, or a slot past the row: unknown.
        let bare = [WORD_TAGGED];
        let one = [crate::Value::from(1i64), crate::Value::from(1i64)];
        assert_eq!(class_slot_kinds(&bare, 0, &one).collect::<Vec<_>>(), [WORD_UNKNOWN, WORD_UNKNOWN]);
    }

    #[test]
    fn a_generic_slot_takes_the_instance_s_own_kind() {
        // Slots: [n, value: T, next: T]; the row knows only `n`.
        let row = [WORD_SCALAR, WORD_UNKNOWN];
        let own = pack_word_kinds([WORD_UNKNOWN, WORD_POINTER, WORD_SCALAR]);
        let slots = [crate::Value::from(1i64); 3];
        assert_eq!(class_slot_kinds(&row, own, &slots).collect::<Vec<_>>(), [WORD_SCALAR, WORD_POINTER, WORD_SCALAR]);
        // A row kind wins over the instance's.
        let own = pack_word_kinds([WORD_POINTER]);
        assert_eq!(class_slot_kinds(&row, own, &slots).collect::<Vec<_>>(), [WORD_SCALAR, WORD_UNKNOWN, WORD_UNKNOWN]);
    }

    fn program(version: u32) -> Vec<u8> {
        let p = ArchivedProgram {
            version,
            static_slot_count: 2,
            constants: vec![7],
            strings: vec!["s".to_string()],
            source_files: Vec::new(),
            debug_locs: Vec::new(),
            debug_lines: Vec::new(),
            fn_symbols: Vec::new(),
            struct_layouts: Vec::new(),
            class_word_kinds: Vec::new(),
            static_word_kinds: Vec::new(),
            startup: vec![crate::StartupOp::Init { entry: 3, slot: 1 }],
            main: Some(4),
            native_mir: vec![1, 2],
            exports: Vec::new(),
            fn_locals: Vec::new(),
            memory: 0,
            memory_options: Default::default(),
            strategy_type: "mem::Counting".into(),
            host_code: Vec::new(),
            externs: Vec::new(),
            strategy_hooks: Vec::new(),
        };
        rkyv::to_bytes::<rkyv::rancor::Error>(&p).unwrap().to_vec()
    }

    #[test]
    fn an_archive_round_trips() {
        let Ok(p) = decode_archived_program(&program(ARCHIVE_VERSION)) else { panic!("decodes") };
        assert_eq!(p.startup, vec![crate::StartupOp::Init { entry: 3, slot: 1 }]);
        assert_eq!(p.main, Some(4));
        assert_eq!(p.native_mir, vec![1, 2]);
    }

    #[test]
    fn another_major_and_a_newer_minor_are_refused() {
        for version in [
            pack_archive_version(ARCHIVE_MAJOR - 1, 0),
            // Both branches used section 32 with different native tables.
            pack_archive_version(8, 60),
            pack_archive_version(8, 84),
            pack_archive_version(ARCHIVE_MAJOR, ARCHIVE_MINOR + 1),
        ] {
            assert!(matches!(decode_archived_program(&program(version)), Err(ArchiveDecodeError::Version(v)) if v == version));
        }
    }

    #[test]
    fn bytes_that_are_no_archive_are_corrupt() {
        assert!(matches!(decode_archived_program(&[0; 8]), Err(ArchiveDecodeError::Corrupt)));
    }
}

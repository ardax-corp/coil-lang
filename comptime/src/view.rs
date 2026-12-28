//! The runtime's objects as they lie in an instance's memory.

use coil_wasm_interp::Memory;
use common::memory_layout as at;

/// Offset or tag `which` of the runtime's object layout.
fn layout(which: i64) -> u64 {
    common::rt_layout::layout_value(which) as u64
}

/// An object's kind (its first byte; `KIND_*` in
/// `compiler/src/prelude/rt.coil`).
pub mod kind {
    pub const STRING: u8 = 1;
    pub const INSTANCE: u8 = 2;
    pub const ENUM: u8 = 3;
    pub const ARRAY: u8 = 6;
}

/// Reads of an instance's memory. An address outside it reads as zeros:
/// the module cannot make this side fail.
#[derive(Clone, Copy)]
pub struct View<'m>(pub &'m Memory);

impl<'m> View<'m> {
    fn bytes<const N: usize>(self, p: u64) -> [u8; N] {
        let p = usize::try_from(p).unwrap_or(usize::MAX);
        self.0.get(p..p.saturating_add(N)).map_or([0; N], |b| b.try_into().expect("its length"))
    }

    pub fn u8(self, p: u64) -> u8 {
        self.bytes::<1>(p)[0]
    }

    pub fn u32(self, p: u64) -> u32 {
        u32::from_le_bytes(self.bytes(p))
    }

    pub fn u64(self, p: u64) -> u64 {
        u64::from_le_bytes(self.bytes(p))
    }

    pub fn slice(self, p: u64, n: u64) -> &'m [u8] {
        let range = usize::try_from(p).ok().zip(usize::try_from(n).ok()).and_then(|(p, n)| Some(p..p.checked_add(n)?));
        range.and_then(|r| self.0.get(r)).unwrap_or_default()
    }

    pub fn words(self, p: u64, n: u64) -> Vec<u64> {
        self.slice(p, n.saturating_mul(8)).as_chunks::<8>().0.iter().map(|b| u64::from_le_bytes(*b)).collect()
    }

    /// The text of string object `o`.
    pub fn string(self, o: u64) -> Option<String> {
        if self.u8(o) != kind::STRING {
            return None;
        }
        let tag = u64::from(self.u8(o + layout(at::STRING_TAG_AT)));
        let bytes = if tag == layout(at::STRING_INLINE_TAG) {
            self.slice(o + layout(at::STRING_INLINE_BYTES_AT), self.u8(o + layout(at::STRING_INLINE_LEN_AT)).into())
        } else if tag == layout(at::STRING_OWNED_TAG) {
            self.slice(self.u64(o + layout(at::STRING_OWNED_PTR_AT)), self.u64(o + layout(at::STRING_OWNED_LEN_AT)))
        } else {
            let start = layout(at::STRING_SHARED_BYTES_AT) + self.u64(o + layout(at::STRING_SHARED_START_AT));
            self.slice(self.u64(o + layout(at::STRING_BUF_AT)).saturating_add(start), self.u32(o + layout(at::STRING_SHARED_LEN_AT)).into())
        };
        Some(String::from_utf8_lossy(bytes).into_owned())
    }

    /// A product object's words (an enum's payload, an instance's fields)
    /// and their packed kinds.
    pub fn store(self, o: u64) -> (Vec<u64>, common::PackedKinds) {
        if u64::from(self.u8(o + layout(at::STORE_TAG_AT))) == layout(at::STORE_INLINE_TAG) {
            let n = self.u8(o + layout(at::STORE_LEN_AT));
            (self.words(o + layout(at::STORE_SLOTS_AT), n.into()), self.u32(o + layout(at::STORE_KINDS_AT)))
        } else {
            let words = self.words(self.u64(o + layout(at::STORE_SPILL_PTR_AT)), self.u64(o + layout(at::STORE_SPILL_LEN_AT)));
            (words, self.u32(o + layout(at::STORE_SPILL_KINDS_AT)))
        }
    }

    pub fn enum_tag(self, o: u64) -> u32 {
        self.u32(o + layout(at::ENUM_TAG_AT))
    }

    pub fn enum_type(self, o: u64) -> u32 {
        self.u32(o + layout(at::ENUM_TYPE_ID_AT))
    }

    pub fn instance_type(self, o: u64) -> u32 {
        self.u32(o + layout(at::INSTANCE_TYPE_ID_AT))
    }

    pub fn array(self, o: u64) -> Array {
        let tag = u64::from(self.u8(o + layout(at::ARRAY_DATA_AT)));
        let at = |which| self.u64(o + layout(which));
        if tag == layout(at::ARRAY_BYTES_TAG) {
            Array::Bytes(self.slice(at(at::ARRAY_BYTES_PTR_AT), at(at::ARRAY_BYTES_LEN_AT)).to_vec())
        } else if tag == layout(at::ARRAY_SINGLES_TAG) {
            let bytes = self.slice(at(at::ARRAY_SINGLES_PTR_AT), at(at::ARRAY_SINGLES_LEN_AT).saturating_mul(4));
            let words = bytes.as_chunks::<4>().0.iter().map(|b| f64::from(f32::from_le_bytes(*b)).to_bits()).collect();
            Array::Words { kind: self.u8(o + layout(at::ARRAY_ELEM_KIND_AT)), words }
        } else if tag == layout(at::ARRAY_LANES_TAG) {
            Array::Lanes {
                k: self.u8(o + layout(at::ARRAY_STRIDE_AT)),
                tag_mask: at(at::ARRAY_TAG_MASK_AT),
                words: self.words(at(at::ARRAY_LANES_PTR_AT), at(at::ARRAY_LANES_LEN_AT)),
            }
        } else {
            Array::Words {
                kind: self.u8(o + layout(at::ARRAY_ELEM_KIND_AT)),
                words: self.words(at(at::ARRAY_PTR_AT), at(at::ARRAY_LEN_AT)),
            }
        }
    }
}

/// An array's elements.
pub enum Array {
    Bytes(Vec<u8>),
    /// One word an element (an `f32` as its double), and their kind.
    Words { kind: u8, words: Vec<u64> },
    /// `k` words an element.
    Lanes { k: u8, tag_mask: u64, words: Vec<u64> },
}

//! Copies the objects that values reach out of an instance, as a
//! [`HeapSnapshot`]: the startup of the program rebuilds them
//! (`snap_restore` in `compiler/src/prelude/rt.coil`).
//!
//! A word is a reference exactly when the runtime takes it for one: pointer
//! kinds, and unknown kinds when they name a live object.

use std::collections::HashMap;

use common::{HeapSnapshot, SnapObject, SnapStep, SnapWord, SnapshotError, Value};

use crate::view::{Array, View, kind};

/// A root to capture: the static slot it is stored to, its value, and the
/// slot's word kind (`common::WORD_*`).
#[derive(Clone, Copy)]
pub struct Root {
    pub slot: u32,
    pub value: u64,
    pub kind: u8,
}

/// What a capture asks of the instance.
pub trait Source {
    fn view(&self) -> View<'_>;
    /// The live object word `w` names (its error bit aside), or 0.
    fn object_of(&mut self, w: u64) -> u64;
    /// The word kinds of the fields of class `type_id`.
    fn class_kinds(&self, type_id: u32) -> &[u8];
}

struct Capture<'s> {
    source: &'s mut dyn Source,
    index: HashMap<u64, u32>,
    /// Objects in table order, with how each was reached.
    found: Vec<(u64, Parent)>,
}

#[derive(Clone, Copy)]
enum Parent {
    Root(usize),
    Object(u32, SnapStep),
}

/// Copy everything `roots` reach into a snapshot.
pub fn capture(source: &mut dyn Source, roots: &[Root]) -> Result<HeapSnapshot, SnapshotError> {
    let mut c = Capture { source, index: HashMap::new(), found: Vec::new() };
    let mut statics = Vec::with_capacity(roots.len());
    for (i, root) in roots.iter().enumerate() {
        statics.push((root.slot, c.word(root.value, root.kind, Parent::Root(i))?));
    }
    // `found` grows while it is walked: each object is visited once.
    let mut objects = Vec::new();
    while objects.len() < c.found.len() {
        objects.push(c.object(objects.len() as u32)?);
    }
    Ok(HeapSnapshot { objects, statics })
}

impl Capture<'_> {
    /// The snapshot form of word `v` of kind `kind`, recording a newly
    /// reached object under `parent`.
    fn word(&mut self, v: u64, kind: u8, parent: Parent) -> Result<SnapWord, SnapshotError> {
        if v == 0 || kind == common::WORD_SCALAR || kind == common::WORD_BYTE {
            return Ok(SnapWord::Raw(v));
        }
        let object = self.source.object_of(v);
        if object == 0 {
            return Ok(SnapWord::Raw(v));
        }
        let err_bit = v & 1 != 0;
        let view = self.source.view();
        let kind = view.u8(object);
        // The shared variants without a payload are the program's own.
        if kind == kind::ENUM && view.store(object).0.is_empty() {
            return Ok(SnapWord::UnitEnum { tag: view.enum_tag(object), err_bit });
        }
        if let Some(what) = unsupported(kind) {
            return Err(self.error(parent, what));
        }
        let index = *self.index.entry(object).or_insert_with(|| {
            self.found.push((object, parent));
            self.found.len() as u32 - 1
        });
        Ok(SnapWord::Ref { index, err_bit })
    }

    /// Snapshot object `at`, recording the objects its words reach.
    fn object(&mut self, at: u32) -> Result<SnapObject, SnapshotError> {
        let object = self.found[at as usize].0;
        let view = self.source.view();
        Ok(match view.u8(object) {
            kind::STRING => SnapObject::String(view.string(object).unwrap_or_default()),
            kind::ARRAY => match view.array(object) {
                Array::Bytes(bytes) => SnapObject::Bytes(bytes),
                Array::Lanes { k, tag_mask, words } => {
                    let kinds = lane_kinds(&words, k, tag_mask);
                    SnapObject::Lanes { k, tag_mask, words: self.words(at, &words, kinds, |i| SnapStep::Element(i / usize::from(k.max(1))))? }
                }
                Array::Words { kind, words } => SnapObject::Array {
                    elem_kind: if matches!(kind, common::WORD_POINTER | common::WORD_SCALAR) { kind } else { common::WORD_UNKNOWN },
                    words: self.words(at, &words, vec![kind; words.len()], SnapStep::Element)?,
                },
            },
            kind::ENUM => {
                let (words, kinds) = view.store(object);
                let (tag, type_id) = (view.enum_tag(object), view.enum_type(object));
                let step = if tag == common::PRODUCT_TAG { SnapStep::TupleElement } else { SnapStep::Payload };
                let each = (0..words.len()).map(|i| common::packed_word_kind(kinds, i)).collect();
                SnapObject::Enum { tag, type_id, kinds, words: self.words(at, &words, each, step)? }
            }
            _ => {
                let (words, kinds) = view.store(object);
                let type_id = view.instance_type(object);
                let values: Vec<Value> = words.iter().map(|w| Value::from(*w)).collect();
                let each = common::class_slot_kinds(self.source.class_kinds(type_id), kinds, &values).collect();
                let words = self.words(at, &words, each, |index| SnapStep::Field { type_id, index })?;
                SnapObject::Instance { type_id, kinds, words }
            }
        })
    }

    fn words(&mut self, at: u32, words: &[u64], kinds: Vec<u8>, step: impl Fn(usize) -> SnapStep) -> Result<Vec<SnapWord>, SnapshotError> {
        words.iter().zip(kinds).enumerate().map(|(i, (w, kind))| self.word(*w, kind, Parent::Object(at, step(i)))).collect()
    }

    fn error(&self, parent: Parent, what: &'static str) -> SnapshotError {
        let mut path = Vec::new();
        let mut at = parent;
        loop {
            match at {
                Parent::Root(root) => {
                    path.reverse();
                    return SnapshotError { root, path, what };
                }
                Parent::Object(object, step) => {
                    path.push(step);
                    at = self.found[object as usize].1;
                }
            }
        }
    }
}

/// The kind of each word of an array of `k` words an element: whether it
/// names an object, by the element's tag or its place (`lane_is_ref` in
/// `rt.coil`).
fn lane_kinds(words: &[u64], k: u8, mask: u64) -> Vec<u8> {
    let k = usize::from(k.max(1));
    let named = |i: usize| match i % k {
        lane if k > 2 => lane < 64 && mask >> lane & 1 == 1,
        0 => words.get(i + 1).is_some_and(|&t| t < 64 && mask >> t & 1 == 1),
        _ => false,
    };
    (0..words.len()).map(|i| if named(i) { common::WORD_POINTER } else { common::WORD_SCALAR }).collect()
}

/// Why an object of kind `kind` cannot be part of a snapshot, if it can't.
fn unsupported(kind: u8) -> Option<&'static str> {
    Some(match kind {
        kind::STRING | kind::ARRAY | kind::ENUM | kind::INSTANCE => return None,
        12 => "a function value",
        7 => "a coroutine",
        13 => "a stream",
        14 => "a thread handle",
        15 => "a channel sender",
        16 => "a channel receiver",
        17 => "a mutex",
        18 => "a read-write lock",
        4 => "a native library handle",
        9 => "a GC root handle",
        10 => "a weak reference",
        _ => "a value of the runtime's",
    })
}

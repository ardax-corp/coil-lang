//! Borrow stable word spans from the runtime. Coil interprets the type
//! descriptions and masks. The heap validates references before use.
use super::super::*;

impl Heap {
    pub(crate) fn rc_children(&self, obj: Object, out: &mut Vec<Object>) {
        #[cfg(debug_assertions)]
        let start = out.len();
        self.owned_words(obj, out);
        #[cfg(debug_assertions)]
        {
            let mut expected = Vec::new();
            self.reference_children(obj, &mut expected);
            assert!(
                out[start..]
                    .iter()
                    .map(Object::addr)
                    .eq(expected.iter().map(Object::addr)),
                "collector disagrees with slot visitor"
            );
        }
    }

    fn owned_words(&self, obj: Object, out: &mut Vec<Object>) {
        let walk = self
            .slab_code()
            .and_then(|code| code.strategy().owned_slots)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::owned_slots,
            ));
        let mut scan = |words: &[Value], mode: u64, stride: u64, mask: u64, kinds: &[u8]| {
            if words.is_empty() {
                return;
            }
            let mut local = [0u64; 32];
            let mut spill;
            let indices = if words.len() <= local.len() {
                &mut local[..words.len()]
            } else {
                spill = vec![0u64; words.len()];
                &mut spill[..]
            };
            let span = [
                words.as_ptr() as u64,
                mode,
                stride,
                mask,
                kinds.as_ptr() as u64,
                kinds.len() as u64,
                indices.as_mut_ptr() as u64,
            ];
            // SAFETY: all spans stay live for the call, including an output
            // word per input. The walker reads only bounded tags.
            let n =
                unsafe { walk.call(std::ptr::null(), span.as_ptr() as u64, words.len() as u64) };
            for &slot in &indices[..n as usize] {
                let v = words[(slot >> 1) as usize];
                let kind = if slot & 1 != 0 {
                    common::WORD_POINTER
                } else {
                    common::WORD_UNKNOWN
                };
                if let Some(o) = self.rc_object_of_kind(v, kind) {
                    out.push(o);
                }
            }
        };
        match obj {
            Object::Instance(gc) => {
                let i = gc.as_ref();
                scan(
                    i.slots(),
                    0,
                    0,
                    i.own_kinds().into(),
                    self.class_field_kinds(i.type_id),
                );
            }
            Object::Enum(gc) => {
                let p = &gc.as_ref().payload;
                scan(p, 0, 0, p.kinds().into(), &[]);
            }
            Object::Array(gc) => {
                let a = gc.as_ref();
                if !a.holds_no_refs()
                    && let Some(words) = a.gc_words()
                {
                    let mask = if a.lanes() == 1 {
                        a.gc_elem_kind().into()
                    } else {
                        a.tag_mask()
                    };
                    scan(words, 1, a.lanes() as u64, mask, &[]);
                }
            }
            Object::Coroutine(gc) => {
                if let Some((homes, mask)) = Self::suspended_frame(obj) {
                    #[cfg(coil_linked_lifetime)]
                    if crate::native::linked_lifetime() {
                        // These are counted edges, never unconditional roots:
                        // a cycle through a suspended generator must still close.
                        let stop = &gc.as_ref().native.as_ref().unwrap().stop;
                        let mut words = [0; 64];
                        // SAFETY: suspended_frame certified the current
                        // publication. No switch can occur during this walk.
                        let Some(n) = (unsafe { stop.capture(homes, mask, &mut words) }) else {
                            // Without certified edges these counts stay external.
                            return;
                        };
                        for &word in &words[..n] {
                            if let Some(o) = self.rc_object(Value::from(word)) { out.push(o); }
                        }
                        return;
                    }
                    let mut indices = [0u64; 64];
                    let span = [0u64, 3, 0, mask, 0, 0, indices.as_mut_ptr() as u64];
                    // SAFETY: mode 3 reads only the mask. Only named homes
                    // exist, so no slice of the entire frame can be made.
                    let n = unsafe { walk.call(std::ptr::null(), span.as_ptr() as u64, 64) };
                    for &slot in &indices[..n as usize] {
                        let i = slot >> 1;
                        assert!(i < 64 && mask & (1 << i) != 0);
                        // SAFETY: the frame is suspended and its ownership bit is set.
                        let word = unsafe { *(homes as *const u64).add(i as usize) };
                        if let Some(o) = self.rc_object(Value::from(word)) {
                            out.push(o);
                        }
                    }
                } else {
                    let c = gc.as_ref();
                    scan(&c.saved_stack, 2, 0, c.saved_live_mask, &[]);
                }
            }
            Object::Root(gc) => {
                if let Some(Member::Object(o)) = &gc.as_ref().payload {
                    out.push(*o);
                }
            }
            Object::Fn(gc) => {
                let f = gc.as_ref();
                scan(&f.captures, 0, 0, f.word_kinds.into(), &[]);
                let rest = f
                    .word_kinds
                    .checked_shr((2 * f.captures.len().min(16)) as u32)
                    .unwrap_or(0);
                scan(&f.captured_args, 0, 0, rest.into(), &[]);
                for member in f.dicts.iter().flatten().flatten() {
                    if let Member::Object(o) = member {
                        out.push(*o);
                    }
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
    }
}

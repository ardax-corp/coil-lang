//! An instance's memory: room taken from the system at once, of which it
//! gives pages as they are written. Coil's runtime asks for its heap's whole
//! region before it uses any of it.

use std::ops::{Deref, DerefMut, Range};

use crate::PAGE;

pub struct Memory {
    at: *mut u8,
    len: usize,
    room: usize,
}

// SAFETY: it owns its bytes, as a `Vec<u8>` does.
unsafe impl Send for Memory {}
unsafe impl Sync for Memory {}

/// The state of a memory, its hole left out.
#[derive(Clone)]
pub(crate) struct Image {
    low: Vec<u8>,
    high: Vec<u8>,
    hole: Range<usize>,
}

impl Memory {
    /// `len` zero bytes, with room for `room`.
    pub(crate) fn new(len: usize, room: usize) -> Result<Self, String> {
        let room = room.max(len).max(PAGE);
        match give::zeroed(room) {
            Some(at) => Ok(Self { at, len, room }),
            None => Err(format!("no memory for {} MiB", room >> 20)),
        }
    }

    /// Grow to `len` bytes; false when the system has none.
    pub(crate) fn grow(&mut self, len: usize) -> bool {
        if len > self.room {
            let Ok(mut new) = Memory::new(len, len.saturating_add(len / 2)) else { return false };
            // What was never written stays so.
            for (to, from) in new.chunks_mut(4096).zip(self.chunks(4096)) {
                if from.iter().any(|b| *b != 0) {
                    to[..from.len()].copy_from_slice(from);
                }
            }
            *self = new;
        }
        self.len = len;
        true
    }

    /// What it holds, where nothing in `hole` was ever written.
    pub(crate) fn image(&self, hole: Range<usize>) -> Image {
        Image { low: self[..hole.start].to_vec(), high: self[hole.end..].to_vec(), hole }
    }

    /// Go back to `image`, where nothing in `hole` was written since.
    pub(crate) fn go_back(&mut self, image: &Image, hole: Range<usize>) {
        let len = image.hole.end + image.high.len();
        // Zeros where something was written that the image has not.
        let written = [(image.hole.start, hole.start.min(image.hole.end)), (len, self.len)];
        for (from, to) in written {
            if from < to {
                self[from..to].fill(0);
            }
        }
        self.len = len;
        self[..image.low.len()].copy_from_slice(&image.low);
        self[image.hole.end..].copy_from_slice(&image.high);
    }
}

impl Deref for Memory {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: `len` bytes of its own block, which started as zeros.
        unsafe { std::slice::from_raw_parts(self.at, self.len) }
    }
}

impl DerefMut for Memory {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `deref`.
        unsafe { std::slice::from_raw_parts_mut(self.at, self.len) }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: its own block, given by `zeroed` with this size.
        unsafe { give::back(self.at, self.room, self.len) };
    }
}

#[cfg(not(target_family = "wasm"))]
mod give {
    use std::alloc::{Layout, alloc_zeroed, dealloc};

    fn layout(n: usize) -> Layout {
        Layout::from_size_align(n, 16).expect("a memory's size")
    }

    /// `n` zero bytes: a block this large comes from the system's fresh
    /// pages, which takes nothing until they are written.
    pub fn zeroed(n: usize) -> Option<*mut u8> {
        // SAFETY: `n` is not zero.
        let at = unsafe { alloc_zeroed(layout(n)) };
        (!at.is_null()).then_some(at)
    }

    pub unsafe fn back(at: *mut u8, n: usize, _used: usize) {
        // SAFETY: the caller's.
        unsafe { dealloc(at, layout(n)) };
    }
}

/// In a module the allocator writes the zeros, so a memory is pages of its
/// own; the module can give none back, and keeps them for the next one.
#[cfg(target_family = "wasm")]
mod give {
    use std::sync::Mutex;

    use crate::PAGE;

    static KEPT: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

    pub fn zeroed(n: usize) -> Option<*mut u8> {
        let mut kept = KEPT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let fits = |(i, k): (usize, &(usize, usize))| (k.1 >= n).then_some((k.1, i));
        if let Some((_, i)) = kept.iter().enumerate().filter_map(fits).min() {
            return Some(kept.swap_remove(i).0 as *mut u8);
        }
        let was = core::arch::wasm32::memory_grow(0, n.div_ceil(PAGE));
        (was != usize::MAX).then_some((was * PAGE) as *mut u8)
    }

    pub unsafe fn back(at: *mut u8, n: usize, used: usize) {
        // SAFETY: the caller's.
        unsafe { std::ptr::write_bytes(at, 0, used) };
        KEPT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((at as usize, n));
    }
}

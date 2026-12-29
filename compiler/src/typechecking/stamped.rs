//! A table that knows when it changed.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(1);

/// A `T` with a stamp that every mutable access replaces, so what was worked
/// out from it is still right exactly while the stamp is the same. No two
/// changes share one: a table swapped for another brings its own.
#[derive(Debug, Clone, Default)]
pub struct Stamped<T> {
    value: T,
    stamp: u64,
}

impl<T> Stamped<T> {
    pub fn stamp(&self) -> u64 {
        self.stamp
    }
}

impl<T> Deref for Stamped<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Stamped<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.stamp = NEXT.fetch_add(1, Ordering::Relaxed);
        &mut self.value
    }
}

#[cfg(test)]
mod tests {
    use super::Stamped;

    #[test]
    fn a_change_is_a_new_stamp() {
        let mut a: Stamped<Vec<i32>> = Stamped::default();
        let mut b = a.clone();
        assert_eq!(a.stamp(), b.stamp());
        a.push(1);
        b.push(2);
        assert_ne!(a.stamp(), b.stamp());
        let was = a.stamp();
        assert_eq!(a.len(), 1);
        assert_eq!(a.stamp(), was);
        std::mem::swap(&mut a, &mut b);
        assert_eq!((b.stamp(), b[0]), (was, 1));
    }
}

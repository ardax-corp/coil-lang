//! The locks the runtime takes: parking_lot's, except on wasm with threads.
//!
//! parking_lot waits through `memory.atomic.wait` only with its `nightly`
//! feature; on stable Rust its wasm parker panics ("Parking not supported on
//! this platform") the first time a lock is contended. With threads on wasm
//! (`cfg(coil_wasm_threads)`: wasm32-wasip1-threads, the Emscripten runner
//! with atomics) these `lock_api` locks wait on std's `Mutex` and `Condvar`
//! instead, which std builds on `memory.atomic.wait` for those targets.

#[cfg(not(all(target_family = "wasm", coil_wasm_threads)))]
pub(crate) use parking_lot::{Mutex, RawMutex, RawRwLock};

#[cfg(all(target_family = "wasm", coil_wasm_threads))]
pub(crate) use wasm::{Mutex, RawMutex, RawRwLock};

#[cfg(all(target_family = "wasm", coil_wasm_threads))]
mod wasm {
    use parking_lot::lock_api::{self, GuardSend};
    use std::sync::{Condvar, Mutex as StdMutex, MutexGuard};
    use std::time::{Duration, Instant};

    pub(crate) type Mutex<T> = lock_api::Mutex<RawMutex, T>;

    /// Waits on `cv` while `blocked(state)`, until `deadline` when one is
    /// given. True when `blocked` is false on return.
    fn wait_while<'a, S>(
        cv: &Condvar,
        mut g: MutexGuard<'a, S>,
        deadline: Option<Instant>,
        blocked: impl Fn(&S) -> bool,
    ) -> (MutexGuard<'a, S>, bool) {
        while blocked(&g) {
            g = match deadline {
                None => cv.wait(g).unwrap_or_else(|e| e.into_inner()),
                Some(t) => {
                    let now = Instant::now();
                    if now >= t {
                        return (g, false);
                    }
                    cv.wait_timeout(g, t - now).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0)
                }
            };
        }
        (g, true)
    }

    pub(crate) struct RawMutex {
        locked: StdMutex<bool>,
        cv: Condvar,
    }

    impl RawMutex {
        fn state(&self) -> MutexGuard<'_, bool> {
            self.locked.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn lock_until(&self, deadline: Option<Instant>) -> bool {
            let (mut g, ok) = wait_while(&self.cv, self.state(), deadline, |locked| *locked);
            if ok {
                *g = true;
            }
            ok
        }
    }

    unsafe impl lock_api::RawMutex for RawMutex {
        #[allow(clippy::declare_interior_mutable_const)]
        const INIT: Self = RawMutex { locked: StdMutex::new(false), cv: Condvar::new() };
        type GuardMarker = GuardSend;

        fn lock(&self) {
            self.lock_until(None);
        }

        fn try_lock(&self) -> bool {
            let mut g = self.state();
            !std::mem::replace(&mut *g, true)
        }

        unsafe fn unlock(&self) {
            *self.state() = false;
            self.cv.notify_one();
        }
    }

    unsafe impl lock_api::RawMutexTimed for RawMutex {
        type Duration = Duration;
        type Instant = Instant;

        fn try_lock_for(&self, timeout: Duration) -> bool {
            self.lock_until(Some(Instant::now() + timeout))
        }

        fn try_lock_until(&self, timeout: Instant) -> bool {
            self.lock_until(Some(timeout))
        }
    }

    /// Readers, or one writer (`readers == -1`). Readers wait while a writer
    /// waits, so writers are not starved.
    struct RwState {
        readers: isize,
        writers_waiting: usize,
    }

    pub(crate) struct RawRwLock {
        state: StdMutex<RwState>,
        cv: Condvar,
    }

    impl RawRwLock {
        fn state(&self) -> MutexGuard<'_, RwState> {
            self.state.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn shared_until(&self, deadline: Option<Instant>) -> bool {
            let (mut g, ok) =
                wait_while(&self.cv, self.state(), deadline, |s| s.readers < 0 || s.writers_waiting > 0);
            if ok {
                g.readers += 1;
            }
            ok
        }

        fn exclusive_until(&self, deadline: Option<Instant>) -> bool {
            let mut g = self.state();
            g.writers_waiting += 1;
            let (mut g, ok) = wait_while(&self.cv, g, deadline, |s| s.readers != 0);
            g.writers_waiting -= 1;
            if ok {
                g.readers = -1;
            } else if g.writers_waiting == 0 {
                // Readers held back for this writer may go now.
                drop(g);
                self.cv.notify_all();
            }
            ok
        }
    }

    unsafe impl lock_api::RawRwLock for RawRwLock {
        #[allow(clippy::declare_interior_mutable_const)]
        const INIT: Self =
            RawRwLock { state: StdMutex::new(RwState { readers: 0, writers_waiting: 0 }), cv: Condvar::new() };
        type GuardMarker = GuardSend;

        fn lock_shared(&self) {
            self.shared_until(None);
        }

        fn try_lock_shared(&self) -> bool {
            let mut g = self.state();
            if g.readers < 0 || g.writers_waiting > 0 {
                return false;
            }
            g.readers += 1;
            true
        }

        unsafe fn unlock_shared(&self) {
            let mut g = self.state();
            g.readers -= 1;
            if g.readers == 0 {
                drop(g);
                self.cv.notify_all();
            }
        }

        fn lock_exclusive(&self) {
            self.exclusive_until(None);
        }

        fn try_lock_exclusive(&self) -> bool {
            let mut g = self.state();
            if g.readers != 0 {
                return false;
            }
            g.readers = -1;
            true
        }

        unsafe fn unlock_exclusive(&self) {
            self.state().readers = 0;
            self.cv.notify_all();
        }
    }

    unsafe impl lock_api::RawRwLockTimed for RawRwLock {
        type Duration = Duration;
        type Instant = Instant;

        fn try_lock_shared_for(&self, timeout: Duration) -> bool {
            self.shared_until(Some(Instant::now() + timeout))
        }

        fn try_lock_shared_until(&self, timeout: Instant) -> bool {
            self.shared_until(Some(timeout))
        }

        fn try_lock_exclusive_for(&self, timeout: Duration) -> bool {
            self.exclusive_until(Some(Instant::now() + timeout))
        }

        fn try_lock_exclusive_until(&self, timeout: Instant) -> bool {
            self.exclusive_until(Some(timeout))
        }
    }
}

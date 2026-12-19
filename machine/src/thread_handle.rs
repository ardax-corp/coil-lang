//! A thread handle's lifecycle and whether a submitted job finds a worker
//! free, written in Coil (`thread/handle.coil`, `thread/submit.coil`) and
//! folded into [`TABLE`] by `machine/build.rs`. The effects (waiting for
//! the result, parking a task, joining or forgetting the OS thread,
//! counting jobs in flight) stay with the callers in [`crate::thread`] and
//! [`crate::reactor`].

use std::sync::atomic::{AtomicU8, Ordering};

/// 18 lifecycle rows of `[NEXT, REPLY]`, then 8 room rows.
const RAW: [u8; 44] = *include_bytes!(concat!(env!("OUT_DIR"), "/thread_handle.bin"));

const OPEN: u8 = 0;
const JOINED: u8 = 1;
#[cfg(test)]
const DETACHED: u8 = 2;

/// What happens to a handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// The program's `join`.
    Join,
    /// The program's `detach`.
    Detach,
    /// A join the runtime makes: the joins after `main`, a fork-join a
    /// panic unwound.
    Claim,
}

/// What the event answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reply {
    /// The event took the handle: wait for the result.
    Wait,
    /// `JoinFailed`.
    Fail,
    /// The task was parked until the thread ends and runs `join` again;
    /// the handle stays open.
    WouldBlock,
    /// The detach took effect.
    Done,
    /// The runtime has nothing to join.
    Skip,
}

fn row(event: Event, state: u8, park: bool) -> (u8, Reply) {
    let i = (event as usize * 3 + state as usize) * 2 + usize::from(park);
    let reply = match RAW[i * 2 + 1] {
        0 => Reply::Wait,
        1 => Reply::Fail,
        2 => Reply::WouldBlock,
        3 => Reply::Done,
        _ => Reply::Skip,
    };
    (RAW[i * 2], reply)
}

/// A handle's state: open, joined or detached, moved only by [`Self::step`].
pub(crate) struct Life(AtomicU8);

impl Life {
    pub(crate) const fn new() -> Self {
        Self(AtomicU8::new(OPEN))
    }

    /// Apply `event`. `park` runs only when a `join` could take the
    /// handle: it parks the joining task until the thread ends and says
    /// whether it did (then the handle stays open). The state moves in
    /// one compare-exchange, so of a `join`, a `detach` and a runtime
    /// join racing for an open handle exactly one takes it.
    pub(crate) fn step(&self, event: Event, park: impl FnOnce() -> bool) -> Reply {
        let mut park = Some(park);
        loop {
            let state = self.0.load(Ordering::SeqCst);
            let (_, reply) = row(event, state, false);
            // Park only once the handle is still there to take.
            let parked = event == Event::Join && reply == Reply::Wait && park.take().is_some_and(|p| p());
            let (next, reply) = row(event, state, parked);
            if next == state
                || self.0.compare_exchange(state, next, Ordering::SeqCst, Ordering::SeqCst).is_ok()
            {
                return reply;
            }
        }
    }

    /// Whether a join took the handle.
    pub(crate) fn joined(&self) -> bool {
        self.0.load(Ordering::SeqCst) == JOINED
    }

    #[cfg(test)]
    pub(crate) fn detached(&self) -> bool {
        self.0.load(Ordering::SeqCst) == DETACHED
    }
}

/// Whether a job submitted now finds a worker free.
pub(crate) fn room(pool: bool, started: bool, free: bool) -> bool {
    RAW[36 + ((usize::from(pool) << 2) | (usize::from(started) << 1) | usize::from(free))] == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rules the two flags `joined` / `detached` kept before the
    /// table, for every state, event and park.
    fn old_rules(event: Event, state: u8, park: bool) -> (u8, Reply) {
        let (joined, detached) = (state == JOINED, state == DETACHED);
        match event {
            Event::Join if joined || detached => (state, Reply::Fail),
            Event::Join if park => (state, Reply::WouldBlock),
            Event::Join => (JOINED, Reply::Wait),
            Event::Detach if joined => (state, Reply::Fail),
            Event::Detach => (DETACHED, Reply::Done),
            Event::Claim if joined || detached => (state, Reply::Skip),
            Event::Claim => (JOINED, Reply::Wait),
        }
    }

    #[test]
    fn the_coil_lifecycle_matches_the_rust_rules() {
        for event in [Event::Join, Event::Detach, Event::Claim] {
            for state in [OPEN, JOINED, DETACHED] {
                for park in [false, true] {
                    assert_eq!(row(event, state, park), old_rules(event, state, park), "{event:?} {state} {park}");
                }
            }
        }
    }

    #[test]
    fn the_coil_room_matches_the_rust_rule() {
        for pool in [false, true] {
            for started in [false, true] {
                for free in [false, true] {
                    assert_eq!(room(pool, started, free), pool && (!started || free), "{pool} {started} {free}");
                }
            }
        }
    }

    #[test]
    fn a_handle_is_taken_once() {
        let life = Life::new();
        assert_eq!(life.step(Event::Join, || true), Reply::WouldBlock);
        assert_eq!(life.step(Event::Detach, || unreachable!()), Reply::Done);
        assert!(life.detached());
        assert_eq!(life.step(Event::Detach, || unreachable!()), Reply::Done);
        assert_eq!(life.step(Event::Join, || panic!("parked a join on a taken handle")), Reply::Fail);
        assert_eq!(life.step(Event::Claim, || unreachable!()), Reply::Skip);

        let life = Life::new();
        assert_eq!(life.step(Event::Join, || false), Reply::Wait);
        assert!(life.joined());
        assert_eq!(life.step(Event::Detach, || unreachable!()), Reply::Fail);
        assert_eq!(life.step(Event::Claim, || unreachable!()), Reply::Skip);
    }

    #[test]
    fn racing_events_take_an_open_handle_once() {
        for _ in 0..200 {
            let life = std::sync::Arc::new(Life::new());
            let takers: Vec<_> = [Event::Join, Event::Detach, Event::Claim, Event::Join]
                .into_iter()
                .map(|event| {
                    let life = std::sync::Arc::clone(&life);
                    std::thread::spawn(move || life.step(event, || false))
                })
                .collect();
            let took = takers
                .into_iter()
                .map(|t| t.join().unwrap())
                .filter(|r| matches!(r, Reply::Wait) || matches!(r, Reply::Done))
                .count();
            assert_eq!(took, 1);
        }
    }
}

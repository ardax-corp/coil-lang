//! The table behind `task::park` (`src/task/park.coil`): the policy of a
//! task parked on an I/O readiness wait. The Coil hooks decide which task
//! owns a wait (a fresh ticket per park), whether its roots are lent while
//! it is parked and retired when it ends, and which event ends it when
//! readiness, a close, its timeout or a cancel overlap. The host allocates
//! and grows the table, passes events in and carries out the actions: it
//! disarms the reactor's wait, forgets the timer, withdraws lent roots and
//! readies the task (`Scheduler::settle_io`).

use crate::io_reactor::WaitToken;
use crate::task::TaskId;

// Compiled into the runtime's bootstrap object.
mod policy {
    unsafe extern "C" {
        #[link_name = "coil_bootstrap_task_park_park_wait"]
        pub fn park_wait(ctx: *const u64, table: u64, request: u64) -> u64;
        #[link_name = "coil_bootstrap_task_park_settle_waits"]
        pub fn settle_waits(ctx: *const u64, table: u64, batch: u64) -> u64;
    }
}

/// Header words: next generation, row capacity, free list head, rows
/// used, live rows, lent rows.
const CAPACITY: usize = 1;
const LIVE: usize = 4;
#[cfg(test)]
const LENT: usize = 5;
const HEADER: usize = 6;
/// Words per row: [ticket, task, token, state].
const ROW: usize = 4;
/// A ticket holds its row in its low 20 bits.
const MAX_ROWS: usize = 1 << 20;
const FIRST_CAPACITY: usize = 8;

/// What the host knows about a wait as it parks (`FACT_*` in park.coil).
pub(crate) const FACT_TIMER: u64 = 1;
pub(crate) const FACT_RETRY: u64 = 2;
#[cfg(test)]
pub(crate) const FACT_COMPLETE: u64 = 4;
pub(crate) const FACT_HOST_CALL: u64 = 8;

/// An event that can end a parked wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Ready = 1,
    Closed = 2,
    Timeout = 3,
    Cancel = 4,
}

/// What the host does for a wait that ended (`settle_waits`' action).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ended {
    pub task: TaskId,
    pub token: WaitToken,
    /// The event that won.
    pub event: Event,
    /// The reactor still holds the wait: cancel it there.
    pub disarm: bool,
    /// The wait's timer is still live: forget it.
    pub clear_timer: bool,
    /// The task's roots were lent: withdraw them before it runs.
    pub retire: bool,
    /// The host call runs again instead of taking the wake as its result.
    pub run_again: bool,
}

impl Ended {
    fn from_words(task: u64, action: u64, token: u64) -> Self {
        let event = match action & 15 {
            1 => Event::Ready,
            2 => Event::Closed,
            3 => Event::Timeout,
            4 => Event::Cancel,
            other => unreachable!("task::park action {other}"),
        };
        Self {
            task,
            token: WaitToken(token),
            event,
            disarm: action & 16 != 0,
            clear_timer: action & 32 != 0,
            retire: action & 64 != 0,
            run_again: action & 128 != 0,
        }
    }
}

/// Storage for the `task::park` table. Only the hooks decide what is in it.
pub(crate) struct ParkTable {
    words: Vec<u64>,
    /// Reused buffer for a settle's events and what it writes back.
    scratch: Vec<u64>,
}

impl Default for ParkTable {
    fn default() -> Self {
        let mut words = vec![0; HEADER + FIRST_CAPACITY * ROW];
        words[0] = 1;
        words[CAPACITY] = FIRST_CAPACITY as u64;
        Self { words, scratch: Vec::new() }
    }
}

impl ParkTable {
    fn at(&mut self) -> u64 {
        self.words.as_mut_ptr() as u64
    }

    /// Parked waits.
    pub(crate) fn live(&self) -> u64 {
        self.words[LIVE]
    }

    /// Parked waits whose roots are lent.
    #[cfg(test)]
    pub(crate) fn lent(&self) -> u64 {
        self.words[LENT]
    }

    fn grow(&mut self) {
        let cap = self.words[CAPACITY] as usize;
        let wider = cap * 2;
        assert!(wider <= MAX_ROWS, "task::park holds at most {MAX_ROWS} waits");
        self.words.resize(HEADER + wider * ROW, 0);
        self.words[CAPACITY] = wider as u64;
    }

    /// Park `task` on `token` with `facts` (`FACT_*`): the wait's ticket,
    /// and whether its roots are lent while it is parked.
    pub(crate) fn park(&mut self, task: TaskId, token: WaitToken, facts: u64) -> (u64, bool) {
        loop {
            let mut request = [task, token.0, facts, 0];
            // SAFETY: the hook reads three request words, writes the
            // fourth and writes rows of this table, whose capacity is in
            // its header.
            let ticket = unsafe { policy::park_wait(std::ptr::null(), self.at(), request.as_mut_ptr() as u64) };
            if ticket != 0 {
                return (ticket, request[3] != 0);
            }
            self.grow();
        }
    }

    /// Settle one turn's `events` (`(ticket, event, token)`): the waits
    /// that end, in the order their tasks run.
    pub(crate) fn settle(&mut self, events: &[(u64, Event, WaitToken)]) -> Vec<Ended> {
        if events.is_empty() {
            return Vec::new();
        }
        let n = events.len();
        let mut batch = std::mem::take(&mut self.scratch);
        batch.clear();
        // [count, out, events], then the out area: a triple per event.
        batch.resize(2 + 3 * n + 3 * n, 0);
        batch[0] = n as u64;
        for (i, &(ticket, event, token)) in events.iter().enumerate() {
            batch[2 + 3 * i..][..3].copy_from_slice(&[ticket, event as u64, token.0]);
        }
        let out = 2 + 3 * n;
        batch[1] = batch[out..].as_mut_ptr() as u64;
        // SAFETY: the batch holds its count, the out pointer (3 * n words
        // inside it) and n events; the hook writes at most one triple per
        // event and touches only this table.
        let ended = unsafe { policy::settle_waits(std::ptr::null(), self.at(), batch.as_ptr() as u64) } as usize;
        let waits = batch[out..][..3 * ended]
            .as_chunks::<3>()
            .0
            .iter()
            .map(|w| Ended::from_words(w[0], w[1], w[2]))
            .collect();
        self.scratch = batch;
        waits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IO: u64 = FACT_HOST_CALL;

    fn one(t: &mut ParkTable, ticket: u64, event: Event, token: u64) -> Option<Ended> {
        let mut ended = t.settle(&[(ticket, event, WaitToken(token))]);
        assert!(ended.len() <= 1);
        ended.pop()
    }

    /// park → wake → repark: the new wait has a new ticket, and an event
    /// for the first one (a late timer, a late readiness) ends nothing.
    #[test]
    fn a_repark_gets_a_fresh_ticket_and_stale_events_lose() {
        let mut t = ParkTable::default();
        let (first, lent) = t.park(7, WaitToken(100), IO | FACT_TIMER);
        assert!(!lent);
        let ended = one(&mut t, first, Event::Ready, 100).expect("readiness ends the wait");
        assert_eq!((ended.task, ended.event, ended.token), (7, Event::Ready, WaitToken(100)));
        assert!(ended.clear_timer && !ended.disarm && !ended.retire && !ended.run_again);
        assert_eq!(t.live(), 0);
        // Parks again (the freed row is reused).
        let (second, _) = t.park(7, WaitToken(101), IO | FACT_TIMER);
        assert_ne!(first, second);
        assert_eq!(first & 0xfffff, second & 0xfffff, "the row is reused");
        assert_eq!(one(&mut t, first, Event::Timeout, 0), None, "the first wait's timer is stale");
        assert_eq!(one(&mut t, first, Event::Ready, 100), None, "delivered once");
        // A report naming the old token with the new ticket loses too.
        assert_eq!(one(&mut t, second, Event::Ready, 100), None);
        let ended = one(&mut t, second, Event::Timeout, 0).expect("its own timeout ends it");
        assert_eq!(ended.event, Event::Timeout);
        assert!(ended.disarm && !ended.clear_timer);
        assert_eq!(t.live(), 0);
    }

    /// Readiness and the deadline in the same turn: readiness wins,
    /// whichever the host reported first.
    #[test]
    fn readiness_wins_over_a_timeout_in_the_same_turn() {
        let mut t = ParkTable::default();
        let (a, _) = t.park(1, WaitToken(10), IO | FACT_TIMER);
        let (b, _) = t.park(2, WaitToken(20), IO | FACT_TIMER);
        let ended = t.settle(&[
            (a, Event::Timeout, WaitToken(0)),
            (b, Event::Timeout, WaitToken(0)),
            (a, Event::Ready, WaitToken(10)),
        ]);
        assert_eq!(ended.len(), 2);
        // The ready task runs first, then the one only its timeout ended.
        assert_eq!((ended[0].task, ended[0].event), (1, Event::Ready));
        assert_eq!((ended[1].task, ended[1].event), (2, Event::Timeout));
        assert!(ended[0].clear_timer && !ended[0].disarm);
        assert!(ended[1].disarm);
    }

    /// A cancel takes the wait even when readiness is in the same turn,
    /// and a close and readiness in one turn end it once, in report order.
    #[test]
    fn cancel_then_reports_in_order_each_wait_once() {
        let mut t = ParkTable::default();
        let (a, _) = t.park(1, WaitToken(10), IO);
        let (b, _) = t.park(2, WaitToken(20), IO);
        let (c, _) = t.park(3, WaitToken(30), IO);
        let ended = t.settle(&[
            (a, Event::Ready, WaitToken(10)),
            (b, Event::Closed, WaitToken(20)),
            (b, Event::Ready, WaitToken(20)),
            (c, Event::Ready, WaitToken(30)),
            (c, Event::Closed, WaitToken(30)),
            (a, Event::Cancel, WaitToken(10)),
        ]);
        let got: Vec<_> = ended.iter().map(|e| (e.task, e.event)).collect();
        assert_eq!(got, [(1, Event::Cancel), (2, Event::Closed), (3, Event::Ready)]);
        assert!(ended[0].disarm, "the reactor still holds a cancelled wait");
        assert!(!ended[1].disarm && !ended[2].disarm, "a close or readiness already took it");
        assert_eq!(t.live(), 0);
    }

    /// A retried host call (a connect in progress) runs again on any wake.
    #[test]
    fn a_retry_wait_runs_its_call_again() {
        let mut t = ParkTable::default();
        let (a, _) = t.park(4, WaitToken(40), IO | FACT_RETRY);
        let ended = one(&mut t, a, Event::Closed, 40).expect("ended");
        assert!(ended.run_again);
    }

    /// Roots: a wait inside a host call is never lent, even with a
    /// complete map; a complete direct wait is, and retiring it is part
    /// of whichever event ends it.
    #[test]
    fn only_a_complete_direct_wait_lends_roots() {
        let mut t = ParkTable::default();
        let (a, lent) = t.park(1, WaitToken(10), IO | FACT_COMPLETE);
        assert!(!lent, "a host call's frame is not in the map");
        let (b, lent) = t.park(2, WaitToken(20), FACT_COMPLETE | FACT_RETRY);
        assert!(!lent, "retry arguments are not in the map");
        let (c, lent) = t.park(3, WaitToken(30), 0);
        assert!(!lent, "an incomplete map defers");
        let (d, lent) = t.park(4, WaitToken(40), FACT_COMPLETE);
        assert!(lent);
        assert_eq!(t.lent(), 1);
        let ended = t.settle(&[
            (a, Event::Cancel, WaitToken(10)),
            (b, Event::Cancel, WaitToken(20)),
            (c, Event::Cancel, WaitToken(30)),
            (d, Event::Timeout, WaitToken(0)),
        ]);
        let retire: Vec<_> = ended.iter().map(|e| (e.task, e.retire)).collect();
        assert_eq!(retire, [(1, false), (2, false), (3, false), (4, true)]);
        assert_eq!(t.lent(), 0);
    }

    /// Readiness for these handle numbers only.
    struct ReadyFor(Vec<i64>);

    impl crate::io_reactor::Poller for ReadyFor {
        fn poll(&self, set: &[(WaitToken, crate::io_handle::WaitHandle, crate::io_reactor::Interest)], _: i32) -> Vec<usize> {
            let ready: Vec<_> = self.0.iter().map(|&n| crate::io_handle::WaitHandle::from_raw_number(n).unwrap().key()).collect();
            (0..set.len()).filter(|&i| ready.contains(&set[i].1.key())).collect()
        }
    }

    /// A scheduler with `tasks` started child tasks, polling with `ready`.
    fn runtime(tasks: u64, ready: Vec<i64>) -> crate::runtime::Runtime {
        use crate::task::{Scheduler, TaskRec};
        let mut rt = crate::runtime::Runtime::new();
        let mut s = Scheduler::new();
        s.reactor = crate::io_reactor::IoReactor::with_poller(Box::new(ReadyFor(ready)));
        let scope = s.open_scope();
        for id in 1..=tasks {
            let mut rec = TaskRec::new(None, scope);
            rec.started = true;
            s.tasks.insert(id, rec);
        }
        rt.sched = Some(Box::new(s));
        rt
    }

    /// Park task `id` on readable `handle` until `deadline`, as `io_wait`
    /// and the driver's park do.
    fn park_on(rt: &mut crate::runtime::Runtime, id: TaskId, handle: i64, deadline: Option<std::time::Instant>) -> WaitToken {
        use crate::task::{Block, TaskState};
        let s = rt.sched.as_mut().unwrap();
        let h = crate::io_handle::WaitHandle::from_raw_number(handle).unwrap();
        let token = s.reactor.register_wait(h, crate::io_reactor::Interest::Readable);
        s.park_io(id, token, deadline, false);
        let rec = s.tasks.get_mut(&id).unwrap();
        rec.state = TaskState::Blocked;
        rec.block = Some(Block::Io(token, Default::default()));
        token
    }

    fn io_result(rt: &crate::runtime::Runtime, id: TaskId) -> Option<Result<(), crate::io::IoErrorTag>> {
        match rt.sched.as_ref().unwrap().tasks[&id].wake {
            Some(crate::task::Wake::Io(r, _)) => Some(r),
            _ => None,
        }
    }

    /// One scheduler turn where both waits' deadlines have passed and one
    /// handle is also ready: that wait ends ready, the other times out
    /// (its reactor wait disarmed), each task is queued once, ready first.
    #[test]
    fn a_turn_ends_each_wait_once_readiness_before_timeout() {
        use crate::io::IoErrorTag;
        let mut rt = runtime(2, vec![7]);
        let past = std::time::Instant::now();
        park_on(&mut rt, 1, 8, Some(past));
        park_on(&mut rt, 2, 7, Some(past));
        assert!(rt.task_wait_events());
        assert_eq!(io_result(&rt, 2), Some(Ok(())), "readiness wins over the deadline");
        assert_eq!(io_result(&rt, 1), Some(Err(IoErrorTag::TimedOut)));
        let s = rt.sched.as_ref().unwrap();
        assert_eq!(s.run_queue.iter().copied().collect::<Vec<_>>(), [2, 1]);
        assert!(s.io_waits.is_empty() && s.parks.live() == 0);
        let eight = crate::io_handle::WaitHandle::from_raw_number(8).unwrap();
        assert!(s.reactor.cancel_waits_for(eight).is_empty(), "the timed-out wait left the reactor");
    }

    /// A sleep and an I/O wait whose deadlines have both passed wake in
    /// deadline order, whatever order their timers were set in; readiness
    /// that came with a deadline still runs first.
    #[test]
    fn expired_sleeps_and_io_timeouts_wake_in_deadline_order() {
        use crate::task::{Block, TaskState};
        let mut rt = runtime(4, vec![7]);
        let now = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        // The I/O wait's timer is set first but is due last.
        park_on(&mut rt, 2, 8, Some(now - ms(1)));
        park_on(&mut rt, 3, 7, Some(now - ms(30)));
        let s = rt.sched.as_mut().unwrap();
        for (id, due) in [(1, now - ms(20)), (4, now - ms(5))] {
            let rec = s.tasks.get_mut(&id).unwrap();
            rec.state = TaskState::Blocked;
            rec.block = Some(Block::Sleep);
            s.add_timer(id, due);
        }
        assert!(rt.task_wait_events());
        let s = rt.sched.as_ref().unwrap();
        // 3 was ready; then by deadline: sleep 1 (-20), sleep 4 (-5), I/O 2 (-1).
        assert_eq!(s.run_queue.iter().copied().collect::<Vec<_>>(), [3, 1, 4, 2]);
        assert_eq!(io_result(&rt, 3), Some(Ok(())));
        assert_eq!(io_result(&rt, 2), Some(Err(crate::io::IoErrorTag::TimedOut)));
        assert!(s.io_waits.is_empty() && s.parks.live() == 0);
    }

    /// A close of a parked I/O wait and a thread completion posted
    /// together: the I/O wake is queued first, as before task::park, and
    /// each task wakes once.
    #[test]
    fn a_posted_close_wakes_before_a_posted_thread_completion() {
        use crate::task::{Block, TaskState, Wake};
        let mut rt = runtime(2, vec![]);
        let token = park_on(&mut rt, 1, 8, None);
        let s = rt.sched.as_mut().unwrap();
        let key = s.peek_thread_key();
        s.add_thread_wait(2, key);
        let rec = s.tasks.get_mut(&2).unwrap();
        rec.state = TaskState::Blocked;
        rec.block = Some(Block::Thread(key));
        // The thread completes first, then the close is posted.
        s.waker.post(key);
        s.waker.post_closed(vec![token]);
        assert!(rt.task_wait_events());
        let s = rt.sched.as_ref().unwrap();
        assert_eq!(s.run_queue.iter().copied().collect::<Vec<_>>(), [1, 2]);
        assert!(matches!(s.tasks[&1].wake, Some(Wake::Io(Err(crate::io::IoErrorTag::AlreadyClosed), _))));
        assert!(matches!(s.tasks[&2].wake, Some(Wake::Retry)));
        assert!(s.io_waits.is_empty() && s.thread_waits.is_empty());
    }

    /// park → wake → repark through the scheduler: the first wait's timer
    /// and its token end nothing once the task waits again.
    #[test]
    fn a_reparked_task_is_not_woken_by_its_earlier_wait() {
        use crate::task::{Block, TaskState, Wake};
        let mut rt = runtime(1, vec![7]);
        let soon = std::time::Instant::now() + std::time::Duration::from_millis(30);
        let first = park_on(&mut rt, 1, 7, Some(soon));
        assert!(rt.task_wait_events());
        assert_eq!(io_result(&rt, 1), Some(Ok(())));
        // The task runs, then parks again on a handle that stays idle.
        let s = rt.sched.as_mut().unwrap();
        s.run_queue.clear();
        let rec = s.tasks.get_mut(&1).unwrap();
        rec.state = TaskState::Running;
        rec.wake = None;
        let second = park_on(&mut rt, 1, 9, None);
        assert_ne!(first, second);
        std::thread::sleep(std::time::Duration::from_millis(40));
        // The first wait's deadline has passed: readiness forgot its
        // timer. Its token is stale.
        let s = rt.sched.as_mut().unwrap();
        assert!(s.expired_timers(std::time::Instant::now()).is_empty());
        s.waker.post_closed(vec![first]);
        assert!(!s.take_posted());
        assert!(s.run_queue.is_empty());
        assert_eq!(s.tasks[&1].block, Some(Block::Io(second, Default::default())));
        assert!(s.tasks[&1].wake.is_none());
        // Its own close ends it once.
        let s = rt.sched.as_mut().unwrap();
        s.waker.post_closed(vec![second, second]);
        assert!(s.take_posted());
        assert!(matches!(s.tasks[&1].wake, Some(Wake::Io(Err(crate::io::IoErrorTag::AlreadyClosed), _))));
        assert_eq!(s.run_queue.len(), 1);
    }

    /// A cancel ends the parked wait: it leaves the reactor, its timer is
    /// forgotten, and a readiness or close reported later wakes nothing.
    #[test]
    fn a_cancelled_wait_leaves_the_reactor_and_wakes_once() {
        let mut rt = runtime(1, vec![7]);
        let soon = std::time::Instant::now() + std::time::Duration::from_millis(5);
        let token = park_on(&mut rt, 1, 7, Some(soon));
        rt.task_request_cancel(1);
        let s = rt.sched.as_mut().unwrap();
        assert_eq!(s.run_queue.iter().copied().collect::<Vec<_>>(), [1]);
        assert_eq!(s.tasks[&1].block, None);
        assert!(s.io_waits.is_empty() && s.parks.live() == 0);
        let seven = crate::io_handle::WaitHandle::from_raw_number(7).unwrap();
        assert!(s.reactor.cancel_waits_for(seven).is_empty());
        s.waker.post_closed(vec![token]);
        assert!(!s.take_posted());
        std::thread::sleep(std::time::Duration::from_millis(10));
        let s = rt.sched.as_mut().unwrap();
        assert!(s.expired_timers(std::time::Instant::now()).is_empty(), "its timer was forgotten");
    }

    /// The table grows past its first capacity and keeps every wait.
    #[test]
    fn the_table_grows_and_keeps_its_waits() {
        let mut t = ParkTable::default();
        let tickets: Vec<_> = (0..40).map(|i| t.park(i, WaitToken(1000 + i), IO).0).collect();
        assert_eq!(t.live(), 40);
        let events: Vec<_> = tickets.iter().enumerate().map(|(i, &k)| (k, Event::Ready, WaitToken(1000 + i as u64))).collect();
        let ended = t.settle(&events);
        assert_eq!(ended.len(), 40);
        assert!(ended.iter().enumerate().all(|(i, e)| e.task == i as u64));
        assert_eq!(t.live(), 0);
    }
}

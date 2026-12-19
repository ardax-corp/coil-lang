//! IO readiness reactor — sibling of the CPU work-stealing [`crate::reactor::Reactor`].
//!
//! `await_*` waits block here via a single-handle wait
//! (`poll` on Unix, `WSAPoll` / `WaitForSingleObject` on Windows). Userland
//! sync adapters reach the same path through `wait_readable` / `wait_writable`.
//! Async waiters register interest and are woken when [`IoReactor::poll_once`]
//! observes readiness.

#[cfg(any(unix, windows))]
use std::io::{self, ErrorKind};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::io::IoErrorTag;
use crate::io_handle::WaitHandle;

/// Readiness interest for a native IO handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interest {
    Readable,
    Writable,
}

impl Interest {
    #[cfg(any(unix, windows))]
    fn poll_events(self) -> i16 {
        #[cfg(unix)]
        {
            match self {
                Self::Readable => libc::POLLIN,
                Self::Writable => libc::POLLOUT,
            }
        }
        #[cfg(windows)]
        {
            match self {
                Self::Readable => win::POLLIN,
                Self::Writable => win::POLLOUT,
            }
        }
    }
}

/// Token identifying an async waiter registered with the reactor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WaitToken(pub u64);

/// The OS readiness call behind [`IoReactor::poll_once`]: given the armed
/// waits and a timeout in milliseconds (0 = just look), the indices of the
/// ready ones. A seam so tests can script readiness without descriptors.
pub(crate) trait Poller: Send + Sync {
    fn poll(&self, set: &[(WaitToken, WaitHandle, Interest)], timeout_ms: i32) -> Vec<usize>;
}

/// `poll` / `WSAPoll` / `WaitForSingleObject` ([`poll_many`]).
struct OsPoller;

impl Poller for OsPoller {
    fn poll(&self, set: &[(WaitToken, WaitHandle, Interest)], timeout_ms: i32) -> Vec<usize> {
        poll_many(set, timeout_ms)
    }
}

// The readiness policy for async waits is Coil (`io::reactor`,
// `src/io/reactor.coil`), compiled into the runtime's bootstrap object.
// Each hook works on the host-owned table under the table lock.
#[allow(dead_code)]
mod policy {
    unsafe extern "C" {
        #[link_name = "coil_bootstrap_io_reactor_register"]
        pub fn register(ctx: *const u64, table: u64, request: u64) -> u64;
        #[link_name = "coil_bootstrap_io_reactor_poll_set"]
        pub fn poll_set(ctx: *const u64, table: u64, out: u64) -> u64;
        #[link_name = "coil_bootstrap_io_reactor_observe"]
        pub fn observe(ctx: *const u64, table: u64, fired: u64) -> u64;
        #[link_name = "coil_bootstrap_io_reactor_disarm"]
        pub fn disarm(ctx: *const u64, table: u64, token: u64) -> u64;
        #[link_name = "coil_bootstrap_io_reactor_close_handle"]
        pub fn close_handle(ctx: *const u64, table: u64, request: u64) -> u64;
        #[link_name = "coil_bootstrap_io_reactor_take_ready"]
        pub fn take_ready(ctx: *const u64, table: u64, out: u64) -> u64;
        #[link_name = "coil_bootstrap_io_reactor_take_token"]
        pub fn take_token(ctx: *const u64, table: u64, token: u64) -> u64;
    }
}

/// Header words of the `io::reactor` table: next token sequence, live
/// rows, ready count, row capacity, free list head, rows used.
const NEXT_SEQUENCE: usize = 0;
const LIVE: usize = 1;
const READY: usize = 2;
const CAPACITY: usize = 3;
const HEADER: usize = 6;
/// A token holds its row in its low 20 bits.
const MAX_ROWS: usize = 1 << 20;
/// Words per row: [token, handle key, interest, state].
const ROW: usize = 4;
const FIRST_CAPACITY: usize = 16;

/// Table words for `capacity` rows: the header, the rows, the ready order,
/// then the armed list (its count and `capacity` row indices).
fn words_for(capacity: usize) -> usize {
    HEADER + capacity * (ROW + 2) + 1
}

/// Storage for the `io::reactor` table. Only the hooks decide what is in
/// it; the host allocates, grows and passes it.
struct Table {
    words: Vec<u64>,
    /// Reused buffer for what `poll_set` writes and `observe` reads.
    scratch: Vec<u64>,
}

fn interest_word(interest: Interest) -> u64 {
    match interest {
        Interest::Readable => 1,
        Interest::Writable => 2,
    }
}

fn interest_of(word: u64) -> Interest {
    if word == 2 { Interest::Writable } else { Interest::Readable }
}

impl Table {
    fn new() -> Self {
        let mut words = vec![0; words_for(FIRST_CAPACITY)];
        words[NEXT_SEQUENCE] = 1;
        words[CAPACITY] = FIRST_CAPACITY as u64;
        Self { words, scratch: Vec::new() }
    }

    fn capacity(&self) -> usize {
        self.words[CAPACITY] as usize
    }

    fn live(&self) -> u64 {
        self.words[LIVE]
    }

    fn ready(&self) -> u64 {
        self.words[READY]
    }

    fn at(&mut self) -> u64 {
        self.words.as_mut_ptr() as u64
    }

    /// Twice the rows: copy the header, the rows, the ready order and the
    /// armed list.
    fn grow(&mut self) {
        let cap = self.capacity();
        let wider = cap * 2;
        assert!(wider <= MAX_ROWS, "io::reactor holds at most {MAX_ROWS} waits");
        let mut words = vec![0; words_for(wider)];
        words[..HEADER + cap * ROW].copy_from_slice(&self.words[..HEADER + cap * ROW]);
        let order = HEADER + cap * ROW;
        let wider_order = HEADER + wider * ROW;
        words[wider_order..][..cap].copy_from_slice(&self.words[order..order + cap]);
        // The armed list: its count, then its row indices.
        words[wider_order + wider..][..=cap].copy_from_slice(&self.words[order + cap..=order + 2 * cap]);
        words[CAPACITY] = wider as u64;
        self.words = words;
    }

    fn register(&mut self, handle: WaitHandle, interest: Interest) -> WaitToken {
        let request = [handle.key(), interest_word(interest)];
        loop {
            // SAFETY: the hook reads two request words and writes rows of
            // this table, whose capacity is in its header.
            let token = unsafe { policy::register(std::ptr::null(), self.at(), request.as_ptr() as u64) };
            if token != 0 {
                return WaitToken(token);
            }
            self.grow();
        }
    }

    fn poll_set(&mut self) -> Vec<(WaitToken, WaitHandle, Interest)> {
        let mut out = std::mem::take(&mut self.scratch);
        out.clear();
        // Sized by the live rows, not the capacity, so a table grown by a
        // burst of waits costs nothing per poll once they are gone.
        out.resize(self.live() as usize * 3, 0);
        // SAFETY: one triple per armed row, and every armed row is live.
        let n = unsafe { policy::poll_set(std::ptr::null(), self.at(), out.as_mut_ptr() as u64) } as usize;
        let set = out[..n * 3]
            .as_chunks::<3>()
            .0
            .iter()
            .map(|w| (WaitToken(w[0]), WaitHandle::from_key(w[1]), interest_of(w[2])))
            .collect();
        self.scratch = out;
        set
    }

    fn observe(&mut self, fired: impl Iterator<Item = (WaitToken, WaitHandle)>) -> usize {
        let mut report = std::mem::take(&mut self.scratch);
        report.clear();
        report.push(0);
        for (token, handle) in fired {
            report.extend([token.0, handle.key()]);
        }
        report[0] = ((report.len() - 1) / 2) as u64;
        // SAFETY: `report` holds its count, then that many pairs.
        let n = unsafe { policy::observe(std::ptr::null(), self.at(), report.as_ptr() as u64) as usize };
        self.scratch = report;
        n
    }

    fn disarm(&mut self, token: WaitToken) -> bool {
        // SAFETY: the hook only touches this table.
        unsafe { policy::disarm(std::ptr::null(), self.at(), token.0) != 0 }
    }

    /// Forget every wait on `handle`; returns their tokens.
    fn close_handle(&mut self, handle: WaitHandle) -> Vec<WaitToken> {
        let mut out = vec![0u64; self.live() as usize];
        let request = [handle.key(), out.as_mut_ptr() as u64];
        // SAFETY: the hook reads the two request words and writes at most
        // one token per live wait to `out`.
        let n = unsafe { policy::close_handle(std::ptr::null(), self.at(), request.as_ptr() as u64) } as usize;
        out[..n].iter().map(|t| WaitToken(*t)).collect()
    }

    fn take_ready(&mut self) -> Vec<WaitToken> {
        let mut out = vec![0u64; self.ready() as usize];
        // SAFETY: one word per ready token.
        let n = unsafe { policy::take_ready(std::ptr::null(), self.at(), out.as_mut_ptr() as u64) } as usize;
        out[..n].iter().map(|t| WaitToken(*t)).collect()
    }

    /// `Some(true)` delivered now, `Some(false)` still armed, `None` not
    /// registered.
    fn take_token(&mut self, token: WaitToken) -> Option<bool> {
        // SAFETY: as `disarm`.
        match unsafe { policy::take_token(std::ptr::null(), self.at(), token.0) } as i64 {
            1 => Some(true),
            0 => Some(false),
            _ => None,
        }
    }

    #[cfg(test)]
    fn holds(&self, token: WaitToken) -> bool {
        self.words[HEADER..HEADER + self.capacity() * ROW]
            .as_chunks::<ROW>()
            .0
            .iter()
            .any(|row| row[3] != 0 && row[0] == token.0)
    }
}

struct Inner {
    table: Mutex<Table>,
    cvar: Condvar,
    poller: Box<dyn Poller>,
}

impl Inner {
    fn new(poller: Box<dyn Poller>) -> Self {
        Self { table: Mutex::new(Table::new()), cvar: Condvar::new(), poller }
    }

    fn table(&self) -> std::sync::MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Per-root runtime IO readiness reactor.
pub struct IoReactor {
    inner: Inner,
}

impl IoReactor {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A reactor whose readiness comes from `poller` (deterministic tests).
    #[cfg(test)]
    pub(crate) fn with_poller(poller: Box<dyn Poller>) -> Arc<Self> {
        Arc::new(Self { inner: Inner::new(poller) })
    }

    /// Block until `handle` is ready for `interest`, or `timeout` elapses.
    ///
    /// Used by sync adapters and connect probes (COI-116). Prefer
    /// [`Self::wait_fd_helping`] when a CPU reactor is available so fork-join
    /// work can progress during the wait.
    pub fn wait_fd(
        &self,
        handle: WaitHandle,
        interest: Interest,
        timeout: Option<Duration>,
    ) -> Result<(), IoErrorTag> {
        poll_one(handle, interest, timeout)
    }

    /// Like [`Self::wait_fd`], but invokes `help` between short poll slices so
    /// the caller can steal CPU jobs / drive other work (true async overlap).
    pub fn wait_fd_helping(
        &self,
        handle: WaitHandle,
        interest: Interest,
        timeout: Option<Duration>,
        mut help: impl FnMut(),
    ) -> Result<(), IoErrorTag> {
        let deadline = timeout.map(|d| Instant::now() + d);
        // Short slices keep help responsive without spinning.
        const SLICE: Duration = Duration::from_millis(1);
        loop {
            // A deadline already past still gets one zero-time look, so a
            // zero timeout is a non-blocking check, not a sure `TimedOut`.
            let slice = match deadline {
                None => Some(SLICE),
                Some(end) => Some(end.saturating_duration_since(Instant::now()).min(SLICE)),
            };
            match poll_one(handle, interest, slice) {
                Ok(()) => return Ok(()),
                Err(IoErrorTag::TimedOut) => {
                    help();
                    if deadline.is_none() {
                        // Infinite wait: TimedOut on slice means not ready yet.
                        continue;
                    }
                    let now = Instant::now();
                    if let Some(end) = deadline
                        && now >= end {
                            return Err(IoErrorTag::TimedOut);
                        }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Register an async waiter; returns a token woken by [`Self::poll_once`].
    pub fn register_wait(&self, handle: WaitHandle, interest: Interest) -> WaitToken {
        self.inner.table().register(handle, interest)
    }

    /// Cancel a waiter (e.g. stream closed); safe if already ready. A
    /// readiness already reported for it is dropped too, so it never ends
    /// a later [`Self::wait_any`].
    pub fn cancel_wait(&self, token: WaitToken) {
        self.inner.table().disarm(token);
    }

    /// Drop every async waiter on this handle (stream close).
    /// Returns the tokens of the waits it dropped, so a scheduler can end
    /// the tasks that were parked on them.
    pub fn cancel_waits_for(&self, handle: WaitHandle) -> Vec<WaitToken> {
        let gone = self.inner.table().close_handle(handle);
        self.inner.cvar.notify_all();
        gone
    }

    #[cfg(test)]
    pub(crate) fn has_wait(&self, token: WaitToken) -> bool {
        self.inner.table().holds(token)
    }

    /// Block until `token` is marked ready (or cancelled → TimedOut-like Other).
    pub fn wait_token(
        &self,
        token: WaitToken,
        timeout: Option<Duration>,
    ) -> Result<(), IoErrorTag> {
        let deadline = timeout.map(|d| Instant::now() + d);
        let mut table = self.inner.table();
        loop {
            match table.take_token(token) {
                Some(true) => return Ok(()),
                None => return Err(IoErrorTag::Other),
                Some(false) => {}
            }
            let wait_dur = match deadline {
                None => Duration::from_millis(50),
                Some(end) => {
                    let now = Instant::now();
                    if now >= end {
                        table.disarm(token);
                        return Err(IoErrorTag::TimedOut);
                    }
                    (end - now).min(Duration::from_millis(50))
                }
            };
            // Drive readiness while waiting.
            drop(table);
            let _ = self.poll_once(Some(Duration::ZERO));
            table = self.inner.table();
            let (guard, timed_out) = self
                .inner
                .cvar
                .wait_timeout(table, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            table = guard;
            if timed_out.timed_out() {
                drop(table);
                let _ = self.poll_once(Some(Duration::ZERO));
                table = self.inner.table();
            }
        }
    }

    /// Poll registered waiters once; marks ready tokens and notifies.
    ///
    /// Returns the number of newly ready waiters.
    pub fn poll_once(&self, timeout: Option<Duration>) -> usize {
        let snapshot = self.inner.table().poll_set();
        if snapshot.is_empty() {
            if let Some(d) = timeout
                && !d.is_zero() {
                    std::thread::sleep(d.min(Duration::from_millis(1)));
                }
            return 0;
        }
        let timeout_ms = match timeout {
            None => 0, // non-blocking by default for poll_once
            Some(d) if d.is_zero() => 0,
            Some(d) => d.as_millis().min(i32::MAX as u128) as i32,
        };
        // The poll runs without the lock: `observe` checks each report again.
        let ready_idx = self.inner.poller.poll(&snapshot, timeout_ms);
        if ready_idx.is_empty() {
            return 0;
        }
        let n = self
            .inner
            .table()
            .observe(ready_idx.into_iter().map(|i| (snapshot[i].0, snapshot[i].1)));
        if n > 0 {
            self.inner.cvar.notify_all();
        }
        n
    }

    /// Take every ready token and forget its waiter (task scheduler).
    pub fn take_ready(&self) -> Vec<WaitToken> {
        self.inner.table().take_ready()
    }

    /// True when at least one async waiter is still registered.
    pub fn has_waiters(&self) -> bool {
        self.inner.table().live() != 0
    }

    /// Block until at least one registered waiter is ready (or `timeout`).
    ///
    /// Returns newly-ready count. Returns `0` immediately when nothing is
    /// registered — callers interleaving CPU yields can loop without parking.
    pub fn wait_any(&self, timeout: Option<Duration>) -> usize {
        if !self.has_waiters() {
            return 0;
        }
        let deadline = timeout.map(|d| Instant::now() + d);
        const SLICE: Duration = Duration::from_millis(50);
        loop {
            let ready = self.inner.table().ready();
            if ready != 0 {
                return ready as usize;
            }
            let slice = match deadline {
                None => Some(SLICE),
                Some(end) => {
                    let now = Instant::now();
                    if now >= end {
                        return 0;
                    }
                    Some((end - now).min(SLICE))
                }
            };
            let n = self.poll_once(slice);
            if n > 0 {
                return n;
            }
            if !self.has_waiters() {
                return 0;
            }
            if let Some(end) = deadline
                && Instant::now() >= end
            {
                return 0;
            }
        }
    }
}

impl Default for IoReactor {
    fn default() -> Self {
        // Prefer Arc::new via IoReactor::new for sharing; Default for tests.
        Self { inner: Inner::new(Box::new(OsPoller)) }
    }
}

fn poll_one(
    handle: WaitHandle,
    interest: Interest,
    timeout: Option<Duration>,
) -> Result<(), IoErrorTag> {
    let timeout_ms = match timeout {
        None => -1,
        Some(d) => d.as_millis().min(i32::MAX as u128) as i32,
    };
    match poll_one_ms(handle, interest, timeout_ms) {
        Ok(true) => Ok(()),
        Ok(false) => Err(IoErrorTag::TimedOut),
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
mod win {
    use std::os::windows::raw::HANDLE;

    pub const POLLIN: i16 = 0x0100 | 0x0200; // POLLRDNORM | POLLRDBAND
    pub const POLLOUT: i16 = 0x0010; // POLLWRNORM
    pub const INFINITE: u32 = 0xFFFF_FFFF;
    pub const WAIT_OBJECT_0: u32 = 0;
    pub const WAIT_TIMEOUT: u32 = 258;

    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)] // the Win32 name
    pub struct WSAPOLLFD {
        pub fd: usize,
        pub events: i16,
        pub revents: i16,
    }

    #[link(name = "ws2_32")]
    unsafe extern "system" {
        pub fn WSAPoll(fds: *mut WSAPOLLFD, nfds: u32, timeout: i32) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn WaitForSingleObject(handle: HANDLE, millis: u32) -> u32;
    }
}

/// `Ok(true)` ready, `Ok(false)` timeout, `Err` hard failure.
fn poll_one_ms(
    handle: WaitHandle,
    interest: Interest,
    timeout_ms: i32,
) -> Result<bool, IoErrorTag> {
    #[cfg(unix)]
    {
        let mut pfd = libc::pollfd {
            fd: handle.as_raw_fd(),
            events: interest.poll_events(),
            revents: 0,
        };
        loop {
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(IoErrorTag::from_error(&err));
            }
            return Ok(rc > 0);
        }
    }
    #[cfg(windows)]
    {
        if let Some(sock) = handle.as_raw_socket() {
            let mut pfd = win::WSAPOLLFD {
                fd: sock as usize,
                events: interest.poll_events(),
                revents: 0,
            };
            loop {
                let rc = unsafe { win::WSAPoll(&mut pfd, 1, timeout_ms) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(IoErrorTag::from_error(&err));
                }
                return Ok(rc > 0);
            }
        }
        let Some(raw) = handle.as_raw_handle() else {
            return Err(IoErrorTag::Other);
        };
        let ms = if timeout_ms < 0 {
            win::INFINITE
        } else {
            timeout_ms as u32
        };
        let rc = unsafe { win::WaitForSingleObject(raw, ms) };
        if rc == win::WAIT_OBJECT_0 {
            Ok(true)
        } else if rc == win::WAIT_TIMEOUT {
            Ok(false)
        } else {
            Err(IoErrorTag::Other)
        }
    }
    // No readiness API (wasm): files and stdio never block for long, so
    // report ready and let the read or write itself wait.
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (handle, interest, timeout_ms);
        Ok(true)
    }
}

fn poll_many(snapshot: &[(WaitToken, WaitHandle, Interest)], timeout_ms: i32) -> Vec<usize> {
    #[cfg(unix)]
    {
        let mut pfds: Vec<libc::pollfd> = snapshot
            .iter()
            .map(|(_, handle, interest)| libc::pollfd {
                fd: handle.as_raw_fd(),
                events: interest.poll_events(),
                revents: 0,
            })
            .collect();
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc <= 0 {
            return Vec::new();
        }
        pfds.iter()
            .enumerate()
            .filter(|(_, p)| p.revents != 0)
            .map(|(i, _)| i)
            .collect()
    }
    #[cfg(windows)]
    {
        let mut ready = Vec::new();
        let mut sock_idx = Vec::new();
        let mut pfds = Vec::new();
        for (i, (_, handle, interest)) in snapshot.iter().enumerate() {
            if let Some(sock) = handle.as_raw_socket() {
                sock_idx.push(i);
                pfds.push(win::WSAPOLLFD {
                    fd: sock as usize,
                    events: interest.poll_events(),
                    revents: 0,
                });
            } else if let Some(raw) = handle.as_raw_handle() {
                let rc = unsafe { win::WaitForSingleObject(raw, 0) };
                if rc == win::WAIT_OBJECT_0 {
                    ready.push(i);
                }
            }
        }
        let sock_timeout = if ready.is_empty() { timeout_ms } else { 0 };
        if !pfds.is_empty() {
            let rc = unsafe { win::WSAPoll(pfds.as_mut_ptr(), pfds.len() as u32, sock_timeout) };
            if rc > 0 {
                for (j, pfd) in pfds.iter().enumerate() {
                    if pfd.revents != 0 {
                        ready.push(sock_idx[j]);
                    }
                }
            }
        } else if ready.is_empty() && timeout_ms > 0 {
            std::thread::sleep(
                Duration::from_millis(timeout_ms as u64).min(Duration::from_millis(1)),
            );
        }
        ready
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = timeout_ms;
        (0..snapshot.len()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let client = TcpStream::connect(addr).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        (client, server)
    }

    fn wait_of(stream: &TcpStream) -> WaitHandle {
        WaitHandle::from_tcp(stream)
    }

    #[test]
    fn take_ready_drains_only_ready_tokens_and_forgets_them() {
        let (r, mut w) = tcp_pair();
        let (quiet, _quiet_peer) = tcp_pair();
        let io = IoReactor::new();
        let ready = io.register_wait(wait_of(&r), Interest::Readable);
        let idle = io.register_wait(wait_of(&quiet), Interest::Readable);
        w.write_all(b"x").expect("write");
        assert!(io.wait_any(Some(Duration::from_secs(5))) > 0);
        assert_eq!(io.take_ready(), vec![ready]);
        assert!(!io.has_wait(ready));
        assert!(io.has_wait(idle));
        assert!(io.take_ready().is_empty());
    }

    #[test]
    fn wait_fd_times_out_on_empty_pipe_read() {
        let (r, w) = tcp_pair();
        let io = IoReactor::new();
        let err = io
            .wait_fd(
                wait_of(&r),
                Interest::Readable,
                Some(Duration::from_millis(20)),
            )
            .expect_err("empty socket must not be readable");
        assert_eq!(err, IoErrorTag::TimedOut);
        drop(r);
        drop(w);
    }

    #[test]
    fn wait_fd_succeeds_when_pipe_has_data() {
        let (r, mut w) = tcp_pair();
        w.write_all(b"x").expect("write");
        let io = IoReactor::new();
        io.wait_fd(
            wait_of(&r),
            Interest::Readable,
            Some(Duration::from_millis(50)),
        )
        .expect("socket with data should be readable");
        drop(r);
        drop(w);
    }

    /// A zero timeout still looks once: ready input is reported, not
    /// `TimedOut` (`io::wait_fd(fd, 0)` as a non-blocking check).
    #[test]
    fn wait_fd_helping_zero_timeout_sees_ready_data() {
        let (r, mut w) = tcp_pair();
        w.write_all(b"x").expect("write");
        let io = IoReactor::new();
        // Let the byte arrive before the zero-time look.
        io.wait_fd(wait_of(&r), Interest::Readable, Some(Duration::from_secs(5)))
            .expect("socket with data should be readable");
        io.wait_fd_helping(wait_of(&r), Interest::Readable, Some(Duration::ZERO), || {})
            .expect("a zero timeout must still see ready data");
        drop(r);
        drop(w);
    }

    #[test]
    fn wait_fd_helping_invokes_help_until_timeout() {
        let (r, w) = tcp_pair();
        let io = IoReactor::new();
        let mut helps = 0usize;
        let err = io
            .wait_fd_helping(
                wait_of(&r),
                Interest::Readable,
                Some(Duration::from_millis(5)),
                || helps += 1,
            )
            .expect_err("must time out");
        assert_eq!(err, IoErrorTag::TimedOut);
        assert!(helps > 0, "help callback should run between poll slices");
        drop(r);
        drop(w);
    }

    #[test]
    fn wait_fd_helping_returns_when_ready_after_help() {
        let (r, mut w) = tcp_pair();
        let io = IoReactor::new();
        let mut helps = 0usize;
        let err = io.wait_fd_helping(
            wait_of(&r),
            Interest::Readable,
            Some(Duration::from_millis(200)),
            || {
                helps += 1;
                if helps == 1 {
                    w.write_all(b"y").expect("write");
                }
            },
        );
        assert!(err.is_ok(), "should become readable after help writes");
        assert!(helps >= 1);
        drop(r);
        drop(w);
    }

    #[test]
    fn register_poll_marks_ready_when_readable() {
        let (r, mut w) = tcp_pair();
        let io = IoReactor::new();
        let tok = io.register_wait(wait_of(&r), Interest::Readable);
        assert_eq!(io.poll_once(Some(Duration::ZERO)), 0);
        w.write_all(b"z").expect("write");
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut n = 0;
        while Instant::now() < deadline {
            n = io.poll_once(Some(Duration::from_millis(10)));
            if n == 1 {
                break;
            }
        }
        assert_eq!(n, 1);
        // Second poll should not re-count the already-done waiter.
        assert_eq!(io.poll_once(Some(Duration::ZERO)), 0);
        io.wait_token(tok, Some(Duration::from_millis(10)))
            .expect("token already ready");
        drop(r);
        drop(w);
    }

    #[test]
    fn wait_token_after_cancel_returns_other() {
        let (r, w) = tcp_pair();
        let io = IoReactor::new();
        let tok = io.register_wait(wait_of(&r), Interest::Readable);
        io.cancel_wait(tok);
        let err = io
            .wait_token(tok, Some(Duration::from_millis(20)))
            .expect_err("cancelled token");
        assert_eq!(err, IoErrorTag::Other);
        drop(r);
        drop(w);
    }

    #[test]
    fn wait_token_times_out_when_never_ready() {
        let (r, w) = tcp_pair();
        let io = IoReactor::new();
        let tok = io.register_wait(wait_of(&r), Interest::Readable);
        let err = io
            .wait_token(tok, Some(Duration::from_millis(30)))
            .expect_err("must time out");
        assert_eq!(err, IoErrorTag::TimedOut);
        // Timed-out wait cancels the registration.
        let err2 = io
            .wait_token(tok, Some(Duration::from_millis(10)))
            .expect_err("already cancelled");
        assert_eq!(err2, IoErrorTag::Other);
        drop(r);
        drop(w);
    }

    /// A waiter that became ready and was then cancelled (its coroutine
    /// finished or re-awaited) must not make later `wait_any` calls return
    /// at once.
    #[test]
    fn cancelled_ready_waiter_does_not_wake_wait_any() {
        for by_handle in [false, true] {
            let (r, mut w) = tcp_pair();
            let io = IoReactor::new();
            let tok = io.register_wait(wait_of(&r), Interest::Readable);
            w.write_all(b"z").expect("write");
            let deadline = Instant::now() + Duration::from_millis(250);
            while io.poll_once(Some(Duration::from_millis(10))) == 0 {
                assert!(Instant::now() < deadline, "socket never became readable");
            }
            if by_handle {
                io.cancel_waits_for(wait_of(&r));
            } else {
                io.cancel_wait(tok);
            }
            let (r2, w2) = tcp_pair();
            let tok2 = io.register_wait(wait_of(&r2), Interest::Readable);
            assert_eq!(
                io.wait_any(Some(Duration::from_millis(30))),
                0,
                "a stale ready token must not end the wait (by_handle={by_handle})"
            );
            io.cancel_wait(tok2);
            drop((r, w, r2, w2));
        }
    }

    #[test]
    fn wait_any_returns_zero_without_waiters() {
        let io = IoReactor::new();
        assert_eq!(io.wait_any(Some(Duration::from_millis(5))), 0);
    }

    #[test]
    fn wait_any_times_out_with_unready_waiter() {
        let (r, w) = tcp_pair();
        let io = IoReactor::new();
        let tok = io.register_wait(wait_of(&r), Interest::Readable);
        assert!(io.has_waiters());
        assert_eq!(
            io.wait_any(Some(Duration::from_millis(30))),
            0,
            "empty socket must not become readable within timeout"
        );
        assert!(
            io.has_waiters(),
            "timed-out wait_any must leave the waiter registered"
        );
        io.cancel_wait(tok);
        drop(r);
        drop(w);
    }

    #[test]
    fn wait_any_batches_two_pipe_waiters() {
        let (r1, mut w1) = tcp_pair();
        let (r2, mut w2) = tcp_pair();
        let io = IoReactor::new();
        let _t1 = io.register_wait(wait_of(&r1), Interest::Readable);
        let _t2 = io.register_wait(wait_of(&r2), Interest::Readable);
        assert_eq!(io.poll_once(Some(Duration::ZERO)), 0);
        w1.write_all(b"a").expect("write");
        w2.write_all(b"b").expect("write");
        let ready = io.wait_any(Some(Duration::from_millis(100)));
        assert!(
            ready >= 1,
            "expected at least one ready waiter, got {ready}"
        );
        drop(r1);
        drop(w1);
        drop(r2);
        drop(w2);
    }

    #[test]
    fn poll_once_empty_returns_zero() {
        let io = IoReactor::new();
        assert_eq!(io.poll_once(Some(Duration::ZERO)), 0);
        assert_eq!(io.poll_once(None), 0);
    }

    #[test]
    fn wait_fd_writable_succeeds_for_connected_tcp() {
        let (r, w) = tcp_pair();
        let io = IoReactor::new();
        io.wait_fd(
            wait_of(&w),
            Interest::Writable,
            Some(Duration::from_millis(50)),
        )
        .expect("connected TCP write end should be writable");
        drop(r);
        drop(w);
    }

    #[test]
    fn wait_fd_file_handle_reports_readable() {
        // Regular files use WaitHandle::File on Windows (WaitForSingleObject) and
        // a pollable fd on Unix — exercise NativeHandle::File → reactor, not only TCP.
        let path = std::env::temp_dir().join("coil_io_reactor_file_wait.bin");
        std::fs::write(&path, b"ready").expect("write");
        let handle = crate::io_handle::NativeHandle::open_file(path.to_str().unwrap(), "r")
            .expect("open file");
        let io = IoReactor::new();
        io.wait_fd(
            handle.wait_handle(),
            Interest::Readable,
            Some(Duration::from_millis(100)),
        )
        .expect("open regular file should be readable");
        drop(handle);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn poll_once_marks_file_waiter_ready() {
        let path = std::env::temp_dir().join("coil_io_reactor_file_poll.bin");
        std::fs::write(&path, b"x").expect("write");
        let handle = crate::io_handle::NativeHandle::open_file(path.to_str().unwrap(), "r")
            .expect("open file");
        let io = IoReactor::new();
        let tok = io.register_wait(handle.wait_handle(), Interest::Readable);
        assert!(
            io.poll_once(Some(Duration::from_millis(20))) >= 1,
            "file waiter should become ready"
        );
        io.wait_token(tok, Some(Duration::from_millis(10)))
            .expect("token already ready");
        drop(handle);
        let _ = std::fs::remove_file(&path);
    }
}

/// Deterministic readiness tests: a scripted [`Poller`] stands in for the
/// OS, so each case says exactly what the poll reports and what happens
/// while it is outstanding.
#[cfg(test)]
mod fake_poller_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{OnceLock, Weak};

    type Set<'a> = &'a [(WaitToken, WaitHandle, Interest)];
    /// One scripted poll: may act on the reactor (the poll is outstanding
    /// then), returns the indices of the set it reports ready.
    type Step = Box<dyn FnOnce(&IoReactor, Set) -> Vec<usize> + Send>;

    #[derive(Default)]
    struct Script {
        steps: Mutex<VecDeque<Step>>,
        /// Each poll: the tokens it was given and its timeout.
        calls: Mutex<Vec<(Vec<WaitToken>, i32)>>,
        owner: OnceLock<Weak<IoReactor>>,
    }

    impl Script {
        fn push(&self, step: Step) {
            self.steps.lock().unwrap().push_back(step);
        }

        fn calls(&self) -> Vec<(Vec<WaitToken>, i32)> {
            self.calls.lock().unwrap().clone()
        }
    }

    struct FakePoller(Arc<Script>);

    impl Poller for FakePoller {
        fn poll(&self, set: Set, timeout_ms: i32) -> Vec<usize> {
            let tokens = set.iter().map(|(t, _, _)| *t).collect();
            self.0.calls.lock().unwrap().push((tokens, timeout_ms));
            let step = self.0.steps.lock().unwrap().pop_front();
            let Some(step) = step else { return Vec::new() };
            let io = self.0.owner.get().and_then(Weak::upgrade).expect("reactor alive");
            step(&io, set)
        }
    }

    fn fake() -> (Arc<IoReactor>, Arc<Script>) {
        let script = Arc::new(Script::default());
        let io = IoReactor::with_poller(Box::new(FakePoller(Arc::clone(&script))));
        assert!(script.owner.set(Arc::downgrade(&io)).is_ok(), "owner set once");
        (io, script)
    }

    /// A descriptor number; the fake poller never touches it.
    fn h(n: i64) -> WaitHandle {
        WaitHandle::from_raw_number(n).expect("descriptor")
    }

    /// Report `tokens` ready, if the poll was given them.
    fn fire(tokens: Vec<WaitToken>) -> Step {
        Box::new(move |_, set: Set| {
            (0..set.len()).filter(|&i| tokens.contains(&set[i].0)).collect()
        })
    }

    /// Run `action` while the poll is outstanding, then report `tokens`.
    fn during(action: impl FnOnce(&IoReactor) + Send + 'static, tokens: Vec<WaitToken>) -> Step {
        Box::new(move |io: &IoReactor, set: Set| {
            action(io);
            fire(tokens)(io, set)
        })
    }

    /// Report every waiter on `handle` in the set, whatever its token.
    fn fire_handle(handle: WaitHandle) -> Step {
        Box::new(move |_, set: Set| (0..set.len()).filter(|&i| set[i].1 == handle).collect())
    }

    #[test]
    fn readiness_is_delivered_exactly_once() {
        let (io, script) = fake();
        let a = io.register_wait(h(5), Interest::Readable);
        script.push(fire(vec![a]));
        assert_eq!(io.poll_once(None), 1);
        // A delivered-but-untaken waiter is not polled or counted again.
        assert_eq!(io.poll_once(None), 0);
        assert_eq!(script.calls().len(), 1, "a ready waiter is not polled again");
        assert_eq!(io.take_ready(), vec![a]);
        assert!(io.take_ready().is_empty());
        assert_eq!(io.wait_token(a, Some(Duration::ZERO)), Err(IoErrorTag::Other));
        assert!(!io.has_waiters());
    }

    #[test]
    fn wait_token_consumes_readiness_once() {
        let (io, script) = fake();
        let a = io.register_wait(h(5), Interest::Writable);
        script.push(fire(vec![a]));
        assert_eq!(io.poll_once(None), 1);
        assert_eq!(io.wait_token(a, Some(Duration::ZERO)), Ok(()));
        assert!(io.take_ready().is_empty(), "wait_token took it");
        assert_eq!(io.wait_token(a, Some(Duration::ZERO)), Err(IoErrorTag::Other));
    }

    #[test]
    fn cancel_while_poll_outstanding_delivers_nothing() {
        let (io, script) = fake();
        let a = io.register_wait(h(5), Interest::Readable);
        let b = io.register_wait(h(6), Interest::Readable);
        script.push(during(move |io| io.cancel_wait(a), vec![a, b]));
        assert_eq!(io.poll_once(None), 1, "only the live waiter counts");
        assert_eq!(io.take_ready(), vec![b]);
        assert!(!io.has_waiters());
        assert_eq!(io.wait_any(Some(Duration::from_millis(5))), 0);
    }

    #[test]
    fn close_while_poll_outstanding_delivers_nothing() {
        let (io, script) = fake();
        let a = io.register_wait(h(5), Interest::Readable);
        let w = io.register_wait(h(5), Interest::Writable);
        let c = io.register_wait(h(6), Interest::Readable);
        script.push(during(
            move |io| {
                let mut gone = io.cancel_waits_for(h(5));
                gone.sort_by_key(|t| t.0);
                assert_eq!(gone, vec![a, w], "the close names the waits it ended");
            },
            vec![a, w, c],
        ));
        assert_eq!(io.poll_once(None), 1);
        assert_eq!(io.take_ready(), vec![c]);
        assert_eq!(io.wait_token(a, Some(Duration::ZERO)), Err(IoErrorTag::Other));
        assert_eq!(io.wait_token(w, Some(Duration::ZERO)), Err(IoErrorTag::Other));
    }

    /// Close descriptor 5 and open a new one with the same number while
    /// the poll that saw the old one is outstanding: the old readiness must
    /// not wake the new waiter, and the new waiter's own readiness arrives.
    #[test]
    fn reused_descriptor_does_not_take_stale_readiness() {
        let (io, script) = fake();
        let old = io.register_wait(h(5), Interest::Readable);
        let new = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&new);
        script.push(during(
            move |io| {
                io.cancel_waits_for(h(5));
                *slot.lock().unwrap() = Some(io.register_wait(h(5), Interest::Readable));
            },
            vec![old],
        ));
        assert_eq!(io.poll_once(None), 0);
        let new = new.lock().unwrap().expect("registered");
        assert_ne!(new, old, "a fresh token for each registration");
        assert!(io.take_ready().is_empty());
        assert_eq!(io.wait_token(new, Some(Duration::ZERO)), Err(IoErrorTag::TimedOut));
        // wait_token's timeout cancelled it: register again, then the new
        // descriptor's own readiness is delivered.
        let again = io.register_wait(h(5), Interest::Readable);
        script.push(fire_handle(h(5)));
        assert_eq!(io.poll_once(None), 1);
        assert_eq!(io.take_ready(), vec![again]);
    }

    /// A task parked on descriptor 5 is woken some other way (a timer),
    /// then parks again on the same descriptor while the poll that saw its
    /// first wait is outstanding: the stale report is dropped.
    #[test]
    fn re_parked_task_does_not_take_stale_readiness() {
        let (io, script) = fake();
        let first = io.register_wait(h(5), Interest::Readable);
        let second = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&second);
        script.push(during(
            move |io| {
                io.cancel_wait(first);
                *slot.lock().unwrap() = Some(io.register_wait(h(5), Interest::Readable));
            },
            vec![first],
        ));
        assert_eq!(io.poll_once(None), 0);
        let second = second.lock().unwrap().expect("registered");
        assert_ne!(second, first);
        assert!(io.take_ready().is_empty());
        assert!(io.has_waiters(), "the re-parked wait stays armed");
        // Its own readiness still arrives, once.
        script.push(fire(vec![second]));
        assert_eq!(io.poll_once(None), 1);
        assert_eq!(io.take_ready(), vec![second]);
        assert!(io.take_ready().is_empty());
    }

    #[test]
    fn cancel_after_ready_drops_the_buffered_readiness() {
        for by_handle in [false, true] {
            let (io, script) = fake();
            let a = io.register_wait(h(5), Interest::Readable);
            let b = io.register_wait(h(6), Interest::Readable);
            script.push(fire(vec![a]));
            assert_eq!(io.poll_once(None), 1);
            if by_handle {
                io.cancel_waits_for(h(5));
            } else {
                io.cancel_wait(a);
            }
            assert_eq!(io.wait_any(Some(Duration::from_millis(5))), 0, "by_handle={by_handle}");
            assert!(io.take_ready().is_empty());
            // The other waiter's later readiness still arrives.
            script.push(fire(vec![b]));
            assert_eq!(io.wait_any(Some(Duration::from_secs(5))), 1);
            assert_eq!(io.take_ready(), vec![b]);
        }
    }

    #[test]
    fn take_ready_keeps_readiness_order_across_polls() {
        let (io, script) = fake();
        let a = io.register_wait(h(5), Interest::Readable);
        let b = io.register_wait(h(6), Interest::Readable);
        script.push(fire(vec![b]));
        script.push(fire(vec![a]));
        assert_eq!(io.poll_once(None), 1);
        assert_eq!(io.poll_once(None), 1);
        assert_eq!(io.take_ready(), vec![b, a]);
    }

    #[test]
    fn wait_token_returns_other_when_cancelled_mid_wait() {
        let (io, script) = fake();
        let a = io.register_wait(h(5), Interest::Readable);
        script.push(during(move |io| io.cancel_wait(a), vec![a]));
        assert_eq!(io.wait_token(a, None), Err(IoErrorTag::Other));
        assert!(io.take_ready().is_empty());
    }

    /// Past the table's first rows: it grows, tokens and the ready order
    /// survive, and freed rows are reused.
    #[test]
    fn table_growth_keeps_tokens_and_ready_order() {
        let (io, script) = fake();
        let early: Vec<_> = (0..10).map(|n| io.register_wait(h(n), Interest::Readable)).collect();
        script.push(fire(vec![early[7], early[2]]));
        assert_eq!(io.poll_once(None), 2);
        let late: Vec<_> = (10..50).map(|n| io.register_wait(h(n), Interest::Writable)).collect();
        assert!(late.iter().chain(&early).all(|t| io.has_wait(*t)));
        script.push(fire(vec![late[39], early[0]]));
        assert_eq!(io.poll_once(None), 2);
        // Within one poll, reports come in poll-set order.
        assert_eq!(io.take_ready(), vec![early[2], early[7], early[0], late[39]]);
        io.cancel_waits_for(h(20));
        assert!(!io.has_wait(late[10]));
        let again = io.register_wait(h(20), Interest::Readable);
        assert!(!early.contains(&again) && !late.contains(&again), "tokens are never reused");
    }

    /// `poll_once(None)` only looks; `wait_any(None)` keeps polling until
    /// something is ready.
    #[test]
    fn poll_once_none_looks_and_wait_any_none_blocks() {
        let (io, script) = fake();
        let a = io.register_wait(h(5), Interest::Readable);
        assert_eq!(io.poll_once(None), 0);
        assert_eq!(io.poll_once(Some(Duration::from_millis(30))), 0);
        let timeouts: Vec<i32> = script.calls().iter().map(|c| c.1).collect();
        assert_eq!(timeouts, vec![0, 30]);
        script.push(fire(vec![]));
        script.push(fire(vec![]));
        script.push(fire(vec![a]));
        assert_eq!(io.wait_any(None), 1);
        let calls = script.calls();
        assert_eq!(calls.len(), 5, "wait_any(None) polled until ready");
        assert!(calls[2..].iter().all(|c| c.1 == 50), "{calls:?}");
        assert_eq!(io.take_ready(), vec![a]);
        assert_eq!(io.wait_any(None), 0, "nothing registered: returns at once");
    }

    /// The poll set holds exactly the armed waits however they left it
    /// (delivered, cancelled, closed), and a close removes only its handle.
    #[test]
    fn poll_set_tracks_armed_waits_through_removals() {
        let (io, script) = fake();
        let tokens: Vec<_> = (0..40).map(|n| io.register_wait(h(n % 8), Interest::Readable)).collect();
        script.push(fire(tokens.iter().copied().step_by(5).collect()));
        assert_eq!(io.poll_once(None), 8);
        for t in tokens.iter().skip(1).step_by(7) {
            io.cancel_wait(*t);
        }
        io.cancel_waits_for(h(3));
        let mut expect: Vec<_> = tokens
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 5 != 0 && i % 7 != 1 && i % 8 != 3)
            .map(|(_, t)| *t)
            .collect();
        assert_eq!(io.poll_once(None), 0);
        let mut polled = script.calls().last().unwrap().0.clone();
        polled.sort_by_key(|t| t.0);
        expect.sort_by_key(|t| t.0);
        assert_eq!(polled, expect);
        // Ready waits on the closed handle left the ready order too.
        let mut ready = io.take_ready();
        ready.sort_by_key(|t| t.0);
        let mut want: Vec<_> = tokens
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 5 == 0 && i % 7 != 1 && i % 8 != 3)
            .map(|(_, t)| *t)
            .collect();
        want.sort_by_key(|t| t.0);
        assert_eq!(ready, want);
    }

    /// After a burst of waits is gone, a poll sees only the few still
    /// armed, and freed rows are handed out again.
    #[test]
    fn poll_after_a_burst_sees_only_live_waits() {
        let (io, script) = fake();
        let burst: Vec<_> = (0..1000).map(|n| io.register_wait(h(n), Interest::Readable)).collect();
        script.push(fire(burst.clone()));
        assert_eq!(io.poll_once(None), 1000);
        assert_eq!(io.take_ready().len(), 1000);
        let few: Vec<_> = (0..3).map(|n| io.register_wait(h(n), Interest::Readable)).collect();
        assert_eq!(io.poll_once(None), 0);
        let calls = script.calls();
        assert_eq!(calls.last().unwrap().0.len(), 3);
        assert!(few.iter().all(|t| !burst.contains(t)), "fresh tokens on reused rows");
    }
}

/// `cargo test --release -p machine --lib burst_probe -- --ignored --nocapture`:
/// a burst of waits, then sustained polling with a few live ones. The cost
/// per round should not grow with the burst.
#[cfg(test)]
mod burst_probe {
    use super::*;

    struct AllReady;
    impl Poller for AllReady {
        fn poll(&self, set: &[(WaitToken, WaitHandle, Interest)], _: i32) -> Vec<usize> {
            (0..set.len()).collect()
        }
    }

    fn run(burst: i64, live: i64, rounds: usize) -> Duration {
        let io = IoReactor::with_poller(Box::new(AllReady));
        let h = |n| WaitHandle::from_raw_number(n).unwrap();
        for n in 0..burst {
            io.register_wait(h(n + 10), Interest::Readable);
        }
        io.poll_once(None);
        assert_eq!(io.take_ready().len() as i64, burst);
        let t = Instant::now();
        for _ in 0..rounds {
            for n in 0..live {
                io.register_wait(h(n + 10), Interest::Readable);
            }
            io.poll_once(None);
            assert_eq!(io.take_ready().len() as i64, live);
        }
        t.elapsed()
    }

    #[test]
    #[ignore]
    fn burst_then_few_live() {
        for burst in [0, 1_000, 10_000, 100_000] {
            let d = run(burst, 4, 100_000);
            eprintln!("burst {burst:>7}: 100k rounds of 4 live waits: {d:?} ({:.0} ns/round)", d.as_nanos() as f64 / 1e5);
        }
    }
}

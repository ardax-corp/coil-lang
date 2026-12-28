//! What compile-time code may ask of the outside, checked against the
//! grants of the evaluation running: `--comptime-read` / `-write` / `-env` /
//! `-net` for the module of the const, `comptime` expression or macro. With
//! no grants (silent folding, `static let`) every IO native fails the
//! evaluation. While recording, each granted call is noted for the result
//! cache.
//!
//! [`Gate`] is the host of an evaluator's instance: the program's calls of
//! host natives come through one function of the module, before which
//! [`Gate::enter`] is asked. What it lets through does its work in the
//! runtime written in Coil, whose system calls are WASI's.

use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use coil_wasm_interp::{Enter, Host, Memory, Trap, Wasi};
use compiler::ComptimeLimits;
use compiler::macros::{ComptimeAccess, ComptimeIo, native_allowed_at_compile_time};

use crate::view::View;

/// The functions of the module the gate stands before.
#[derive(Clone, Copy)]
pub enum Hook {
    /// Every host native the program calls.
    Native,
    /// The runtime's calls of the system's sockets, which WASI has not.
    Dial,
    Shutdown,
    Option,
    PeerName,
    OwnName,
}

impl Hook {
    /// Those besides [`Self::Native`], with the runtime's body of each.
    pub const SOCKETS: [(Self, &'static str); 5] = [
        (Self::Dial, "coil_rt::wasi_tcp_dial"),
        (Self::Shutdown, "coil_rt::wasi_shutdown"),
        (Self::Option, "coil_rt::wasi_setsockopt"),
        (Self::PeerName, "coil_rt::wasi_getpeername"),
        (Self::OwnName, "coil_rt::wasi_getsockname"),
    ];

    fn of(n: u32) -> Self {
        Self::SOCKETS.iter().map(|s| s.0).find(|h| *h as u32 == n).unwrap_or(Self::Native)
    }
}

/// What the program printed.
#[derive(Clone, Default)]
pub struct Printed(Arc<Mutex<Vec<u8>>>);

impl Printed {
    fn bytes(&self) -> std::sync::MutexGuard<'_, Vec<u8>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn clear(&self) {
        self.bytes().clear();
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes()).trim().to_string()
    }
}

impl std::io::Write for Printed {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub struct Gate {
    pub wasi: Wasi,
    /// Why each body without code has none.
    refused: Vec<String>,
    /// The grants of the evaluation running.
    pub io: Option<Arc<ComptimeIo>>,
    /// The IO it does, when that is noted.
    record: Option<Vec<ComptimeAccess>>,
    /// When its IO calls start to fail, and after how many seconds that is.
    deadline: Option<(Instant, u64)>,
}

/// What a gated native checks before it runs.
#[derive(Clone, Copy)]
enum Check {
    /// Argument `0` is a path it reads.
    Read,
    /// Arguments `.0..` (all of them up to `.1`) are paths it writes.
    Write(usize, usize),
    /// `fs_copy(from, to)`.
    Copy,
    /// `open(path, mode)`: as its mode says.
    Open,
    /// Argument `0` names an environment variable.
    Env,
    /// A stream operation: the stream came from a granted `open` or connect.
    Stream,
    /// `tcp_connect(host, port)` / `tcp_connect_timeout(host, port, ms)`.
    Net,
}

fn check_of(name: &str) -> Option<Check> {
    Some(match name {
        "fs_exists" | "fs_is_file" | "fs_is_dir" | "fs_is_symlink" | "fs_metadata" | "fs_read_link" | "fs_list_dir"
        | "fs_realpath" => Check::Read,
        "fs_create_dir" | "fs_create_dir_all" | "fs_remove_file" | "fs_remove_dir" | "fs_remove_dir_all" => {
            Check::Write(0, 1)
        }
        "fs_rename" => Check::Write(0, 2),
        // The link is what it creates; reading through it is checked again.
        "fs_symlink" => Check::Write(1, 2),
        "fs_copy" => Check::Copy,
        "open" => Check::Open,
        "env_var" => Check::Env,
        "read" | "write" | "close" | "write_from" | "await_readable" | "await_writable" | "tcp_peer_addr"
        | "tcp_local_addr" | "tcp_set_nodelay" | "tcp_shutdown" => Check::Stream,
        "tcp_connect" | "tcp_connect_timeout" => Check::Net,
        _ => return None,
    })
}

/// The host natives' names by id.
fn native_name(id: u64) -> &'static str {
    static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        let mut names = Vec::new();
        for (name, id) in common::host_native_ids() {
            names.resize(names.len().max(id + 1), "");
            names[id] = name;
        }
        names
    });
    names.get(id as usize).copied().unwrap_or_default()
}

impl Gate {
    pub fn new(wasi: Wasi, refused: Vec<String>) -> Self {
        Self { wasi, refused, io: None, record: None, deadline: None }
    }

    /// Start one evaluation with `io`: its IO calls fail once `secs` pass.
    pub fn begin(&mut self, io: Option<Arc<ComptimeIo>>, record: bool, secs: u64) {
        self.io = io;
        self.record = record.then(Vec::new);
        self.deadline = Some((Instant::now() + Duration::from_secs(secs), secs));
    }

    /// Forget the clock: what is left is the report of how it failed.
    pub fn stop_clock(&mut self) {
        self.deadline = None;
    }

    /// The evaluation is over: the IO it did, each once, when that was
    /// noted, and what is wrong when it ran past its clock.
    pub fn end(&mut self) -> (Vec<ComptimeAccess>, Option<String>) {
        let late = self.clock_ran_out();
        self.io = None;
        self.deadline = None;
        (self.record.take().unwrap_or_default(), late)
    }

    /// Milliseconds one network wait may take now: at most
    /// [`ComptimeLimits::NET_OP_SECS`], and a little past the end of the
    /// clock, so a wait cut short by it ends the evaluation late
    /// ([`Self::clock_ran_out`]).
    fn net_wait(&self) -> Duration {
        let op = Duration::from_secs(ComptimeLimits::NET_OP_SECS);
        let left = |end: Instant| end.saturating_duration_since(Instant::now()) + Duration::from_millis(100);
        self.deadline.map_or(op, |(end, _)| op.min(left(end))).max(Duration::from_millis(1))
    }

    /// The error of an evaluation that is past its clock.
    fn clock_ran_out(&self) -> Option<String> {
        let (end, secs) = self.deadline?;
        (Instant::now() >= end)
            .then(|| format!("it ran out of time: an evaluation may take {secs} s (`--comptime-timeout SECS` raises it)"))
    }

    fn check_clock(&self) -> Result<(), String> {
        self.clock_ran_out().map_or(Ok(()), Err)
    }

    fn note(&mut self, access: ComptimeAccess) {
        if let Some(list) = &mut self.record
            && !list.contains(&access)
        {
            list.push(access);
        }
    }

    /// A read of `path`, with what it sees before the native runs.
    fn note_read(&mut self, path: &str) {
        let Some(list) = &mut self.record else { return };
        let path = compiler::macros::absolute_path(Path::new(path));
        if !list.iter().any(|a| matches!(a, ComptimeAccess::Read { path: p, .. } if *p == path)) {
            let digest = compiler::comptime_cache::path_digest(&path);
            list.push(ComptimeAccess::Read { path, digest });
        }
    }

    fn note_write(&mut self, path: &str) {
        if self.record.is_some() {
            self.note(ComptimeAccess::Write(compiler::macros::absolute_path(Path::new(path))));
        }
    }

    /// Whether the program may call native `id` with the argument words at
    /// `args`.
    fn native(&mut self, view: View, id: u64, args: &[u64]) -> Result<(), String> {
        if id == u64::from(coil_wasm::coil_rt::REFUSED) {
            return Err(self.refused.get(args.first().map_or(0, |i| *i as usize)).cloned().unwrap_or_default());
        }
        let name = native_name(id);
        // Only auto-par calls `thread_spawn_shared`, and the runtime here
        // starts no thread: it says so.
        if native_allowed_at_compile_time(name) || name == common::THREAD_SPAWN_SHARED_NATIVE {
            return Ok(());
        }
        let Some(check) = check_of(name) else {
            return Err(format!("`{name}` is not available while compiling"));
        };
        let Some(io) = self.io.clone() else {
            return Err(format!(
                "`{name}` is not available here: only a `const`, a `comptime` expression or a macro may do IO while compiling"
            ));
        };
        self.check_clock()?;
        self.check(&io, check, view, args)
    }

    fn check(&mut self, io: &ComptimeIo, check: Check, view: View, args: &[u64]) -> Result<(), String> {
        let text = |i: usize| args.get(i).and_then(|&v| view.string(v));
        let arg = |i: usize| text(i).ok_or_else(|| "a path argument is not a string".to_string());
        match check {
            Check::Read => self.read(io, &arg(0)?),
            Check::Write(from, to) => (from..to).try_for_each(|i| self.write(io, &arg(i)?)),
            Check::Copy => {
                self.read(io, &arg(0)?)?;
                self.write(io, &arg(1)?)
            }
            Check::Open => {
                let path = arg(0)?;
                let caps = common::open_mode_caps(text(1).as_deref());
                if caps.contains(common::Caps::READ) {
                    self.read(io, &path)?;
                }
                if caps.contains(common::Caps::WRITE) {
                    self.write(io, &path)?;
                }
                Ok(())
            }
            Check::Env => {
                let name = arg(0)?;
                io.check_env(&name)?;
                self.note(ComptimeAccess::Env(name));
                Ok(())
            }
            Check::Stream => Ok(()),
            Check::Net => {
                let host = arg(0)?;
                let port = args.get(1).map_or(0, |v| *v as i64);
                io.check_net(&host, port)?;
                self.note(ComptimeAccess::Net(format!("{host}:{port}")));
                Ok(())
            }
        }
    }

    fn read(&mut self, io: &ComptimeIo, path: &str) -> Result<(), String> {
        io.check_read(path)?;
        self.note_read(path);
        Ok(())
    }

    fn write(&mut self, io: &ComptimeIo, path: &str) -> Result<(), String> {
        io.check_write(path)?;
        self.note_write(path);
        Ok(())
    }

    /// A granted connect, waiting at most [`Self::net_wait`] (less when the
    /// call asked for less), with each read and write on the stream bounded
    /// by what that is then: the descriptor, or `-1 -` WASI's error.
    fn dial(&mut self, view: View, args: &[u64]) -> i64 {
        let &[at, n, port, ms] = args else { return -1 - 28 };
        let host = String::from_utf8_lossy(view.slice(at, n)).into_owned();
        let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(&host);
        let Ok(port) = u16::try_from(port as i64) else { return -1 - 28 };
        let mut wait = self.net_wait();
        if ms as i64 > 0 {
            wait = wait.min(Duration::from_millis(ms));
        }
        let end = Instant::now() + wait;
        let mut stream = Err(std::io::ErrorKind::NotFound.into());
        for a in (host, port).to_socket_addrs().into_iter().flatten() {
            let left = end.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
            stream = TcpStream::connect_timeout(&a, left);
            if stream.is_ok() {
                break;
            }
        }
        match stream {
            Ok(s) => {
                let wait = Some(self.net_wait());
                let _ = s.set_read_timeout(wait);
                let _ = s.set_write_timeout(wait);
                self.wasi.add_stream(s).into()
            }
            Err(e) => -1 - i64::from(coil_wasm_interp::errno(&e)),
        }
    }

    /// A socket call of the runtime's on a stream [`Self::dial`] made: C's
    /// result. `None` for one there is nothing to do for here.
    fn socket(&mut self, memory: &mut Memory, hook: Hook, args: &[u64]) -> Option<()> {
        let s = self.wasi.stream(*args.first()? as u32)?;
        match (hook, args) {
            (Hook::Shutdown, &[_, how]) => {
                let how = match how {
                    0 => Shutdown::Read,
                    1 => Shutdown::Write,
                    _ => Shutdown::Both,
                };
                s.shutdown(how).ok()
            }
            // `TCP_NODELAY`.
            (Hook::Option, &[_, 6, 1, p, _]) => s.set_nodelay(View(memory).u32(p) != 0).ok(),
            (Hook::PeerName, &[_, at, _]) => put_address(memory, at, &s.peer_addr().ok()?),
            (Hook::OwnName, &[_, at, _]) => put_address(memory, at, &s.local_addr().ok()?),
            _ => None,
        }
    }
}

/// `a` at `at` as the runtime reads a `sockaddr` (`addr_host`, `addr_port`).
fn put_address(memory: &mut Memory, at: u64, a: &SocketAddr) -> Option<()> {
    let out = memory.get_mut(at as usize..at as usize + 24)?;
    out[2..4].copy_from_slice(&a.port().to_be_bytes());
    match a {
        SocketAddr::V4(a) => {
            out[..2].copy_from_slice(&2u16.to_le_bytes());
            out[4..8].copy_from_slice(&a.ip().octets());
        }
        SocketAddr::V6(a) => {
            out[..2].copy_from_slice(&10u16.to_le_bytes());
            out[8..24].copy_from_slice(&a.ip().octets());
        }
    }
    Some(())
}

impl Host for Gate {
    fn call(&mut self, memory: &mut Memory, index: u32, args: &[u64]) -> Result<u64, Trap> {
        let out = self.wasi.call(memory, index, args)?;
        // A wait that ran into the end of the clock ends the evaluation.
        if self.io.is_some() {
            self.check_clock().map_err(Trap::Host)?;
        }
        Ok(out)
    }

    fn enter(&mut self, memory: &mut Memory, hook: u32, args: &[u64]) -> Result<Enter, Trap> {
        match Hook::of(hook) {
            Hook::Native => {
                let &[_, id, _, at, n] = args else { return Err(Trap::Host("a native without arguments".to_string())) };
                let view = View(memory);
                self.native(view, id, &view.words(at, n)).map_err(Trap::Host)?;
                Ok(Enter::Go)
            }
            Hook::Dial => {
                let out = self.dial(View(memory), args);
                self.check_clock().map_err(Trap::Host)?;
                Ok(Enter::Return(out as u64))
            }
            hook => Ok(self.socket(memory, hook, args).map_or(Enter::Go, |()| Enter::Return(0))),
        }
    }
}

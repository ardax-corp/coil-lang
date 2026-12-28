//! WASI preview 1 for a module that runs here: what Coil's runtime calls of
//! it (`coil-wasm`'s `WASI` list), on Rust's standard library.
//!
//! Paths are the program's own. The working directory is preopened as `.`
//! and the root as `/`, so a path it has goes to the system as it is
//! written. What a program may open is decided before it gets here
//! ([`crate::Host::enter`], and the grants `coil` checks at compile time).

use std::collections::HashMap;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, IsTerminal, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{Memory, Module, Trap};

/// An open descriptor.
enum Fd {
    Stdin,
    Stdout,
    Stderr,
    /// A directory the program was given, and what its paths start with.
    Given(&'static str),
    File(File, bool),
    /// A directory opened to be listed: its entries' names, once read.
    Dir(PathBuf, Option<Vec<(String, u8, u64)>>),
    Tcp(TcpStream),
}

pub struct Wasi {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Where the standard streams go: this process's own when `None`.
    pub stdout: Option<Box<dyn Write + Send>>,
    pub stderr: Option<Box<dyn Write + Send>>,
    /// The program may read this process's standard input.
    pub stdin: bool,
    fds: HashMap<u32, Fd>,
    calls: Vec<Option<Call>>,
    started: Instant,
}

macro_rules! calls {
    ($($name:ident)*) => {
        #[derive(Clone, Copy)]
        #[allow(non_camel_case_types)]
        enum Call { $($name),* }

        impl Call {
            fn named(name: &str) -> Option<Self> {
                match name {
                    $(stringify!($name) => Some(Call::$name),)*
                    _ => None,
                }
            }
        }
    };
}

calls! {
    args_get args_sizes_get environ_get environ_sizes_get clock_time_get fd_close fd_fdstat_get fd_filestat_get
    fd_prestat_get fd_prestat_dir_name fd_read fd_readdir fd_seek fd_write path_create_directory path_filestat_get
    path_open path_readlink path_remove_directory path_rename path_symlink path_unlink_file poll_oneoff proc_exit
    random_get sched_yield
}

/// WASI's error numbers that are used here.
const BADF: u16 = 8;
const FAULT: u16 = 21;
const INVAL: u16 = 28;
const IO: u16 = 29;
const NOTDIR: u16 = 54;
const NOTSUP: u16 = 58;
const TIMEDOUT: u16 = 73;

type Done = Result<(), u16>;

/// WASI's number of a system's error.
pub fn errno(e: &io::Error) -> u16 {
    match e.kind() {
        ErrorKind::PermissionDenied => 2,
        ErrorKind::AddrInUse => 3,
        ErrorKind::AddrNotAvailable => 4,
        ErrorKind::WouldBlock => 6,
        ErrorKind::ConnectionAborted => 13,
        ErrorKind::ConnectionRefused => 14,
        ErrorKind::ConnectionReset => 15,
        ErrorKind::AlreadyExists => 20,
        ErrorKind::HostUnreachable => 23,
        ErrorKind::Interrupted => 27,
        ErrorKind::InvalidInput | ErrorKind::InvalidData => INVAL,
        ErrorKind::IsADirectory => 31,
        ErrorKind::NetworkUnreachable => 40,
        ErrorKind::NotFound => 44,
        ErrorKind::StorageFull => 51,
        ErrorKind::NotConnected => 53,
        ErrorKind::NotADirectory => NOTDIR,
        ErrorKind::DirectoryNotEmpty => 55,
        ErrorKind::Unsupported => NOTSUP,
        ErrorKind::BrokenPipe => 64,
        ErrorKind::ReadOnlyFilesystem => 69,
        ErrorKind::TimedOut => TIMEDOUT,
        ErrorKind::CrossesDevices => 75,
        _ => other_errno(e),
    }
}

/// A stream's: it always waits, so one that would block ran into its limit
/// ([`TcpStream::set_read_timeout`]).
fn tcp_errno(e: &io::Error) -> u16 {
    if e.kind() == ErrorKind::WouldBlock { TIMEDOUT } else { errno(e) }
}

/// What the standard library has no stable kind for.
fn other_errno(e: &io::Error) -> u16 {
    // `ELOOP` and `ENAMETOOLONG` of Linux and macOS.
    match e.raw_os_error() {
        Some(40) if cfg!(target_os = "linux") => 32,
        Some(36) if cfg!(target_os = "linux") => 37,
        Some(62) if cfg!(target_vendor = "apple") => 32,
        Some(63) if cfg!(target_vendor = "apple") => 37,
        Some(n) if cfg!(target_family = "wasm") => n as u16,
        _ => IO,
    }
}

/// Memory reads and writes of a call; an address past the end is `FAULT`.
struct Mem<'a>(&'a mut Memory);

impl Mem<'_> {
    fn bytes(&self, at: u64, n: u64) -> Result<&[u8], u16> {
        let at = at as u32 as usize;
        self.0.get(at..at + n as u32 as usize).ok_or(FAULT)
    }

    fn bytes_mut(&mut self, at: u64, n: u64) -> Result<&mut [u8], u16> {
        let at = at as u32 as usize;
        self.0.get_mut(at..at + n as u32 as usize).ok_or(FAULT)
    }

    fn put(&mut self, at: u64, b: &[u8]) -> Done {
        self.bytes_mut(at, b.len() as u64)?.copy_from_slice(b);
        Ok(())
    }

    fn u32(&self, at: u64) -> Result<u32, u16> {
        Ok(u32::from_le_bytes(self.bytes(at, 4)?.try_into().expect("4 bytes")))
    }

    fn u64(&self, at: u64) -> Result<u64, u16> {
        Ok(u64::from_le_bytes(self.bytes(at, 8)?.try_into().expect("8 bytes")))
    }

    fn put_u32(&mut self, at: u64, v: u32) -> Done {
        self.put(at, &v.to_le_bytes())
    }

    fn put_u64(&mut self, at: u64, v: u64) -> Done {
        self.put(at, &v.to_le_bytes())
    }

    fn text(&self, at: u64, n: u64) -> Result<&str, u16> {
        std::str::from_utf8(self.bytes(at, n)?).map_err(|_| INVAL)
    }

    /// The buffers of an `iovec` list.
    fn buffers(&self, at: u64, n: u64) -> Result<Vec<(u64, u64)>, u16> {
        (0..u64::from(n as u32)).map(|i| Ok((self.u32(at + i * 8)?.into(), self.u32(at + i * 8 + 4)?.into()))).collect()
    }
}

fn nanos(t: io::Result<SystemTime>) -> u64 {
    t.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as u64)
}

fn kind(m: &Metadata) -> u8 {
    let t = m.file_type();
    if t.is_dir() {
        3
    } else if t.is_symlink() {
        7
    } else if t.is_file() {
        4
    } else {
        2
    }
}

/// The device, the inode and the number of links.
fn identity(m: &Metadata) -> (u64, u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (m.dev(), m.ino(), m.nlink())
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        (0, 0, 1)
    }
}

fn put_stat(mem: &mut Mem, at: u64, m: &Metadata) -> Done {
    let (dev, ino, links) = identity(m);
    let mut b = [0u8; 64];
    let mut put = |at: usize, v: u64| b[at..at + 8].copy_from_slice(&v.to_le_bytes());
    put(0, dev);
    put(8, ino);
    put(16, kind(m).into());
    put(24, links);
    put(32, m.len());
    put(40, nanos(m.accessed()));
    put(48, nanos(m.modified()));
    put(56, nanos(m.modified()));
    mem.put(at, &b)
}

fn symlink(target: &str, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    return if link.parent().unwrap_or(Path::new("")).join(target).is_dir() {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    };
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(ErrorKind::Unsupported.into())
    }
}

/// Random bytes: the standard library's own seeds, which it takes from the
/// system.
fn random(out: &mut [u8]) {
    use std::hash::{BuildHasher, Hasher, RandomState};
    for (i, chunk) in out.chunks_mut(8).enumerate() {
        let mut h = RandomState::new().build_hasher();
        h.write_usize(i);
        chunk.copy_from_slice(&h.finish().to_le_bytes()[..chunk.len()]);
    }
}

impl Wasi {
    /// The calls `module` imports; one that is not WASI's traps.
    pub fn new(module: &Module) -> Self {
        let fds = [(0, Fd::Stdin), (1, Fd::Stdout), (2, Fd::Stderr), (3, Fd::Given("")), (4, Fd::Given("/"))].into();
        Self {
            args: Vec::new(),
            env: Vec::new(),
            stdout: None,
            stderr: None,
            stdin: false,
            fds,
            calls: module.imports.iter().map(|i| if i.module == "wasi_snapshot_preview1" { Call::named(&i.name) } else { None }).collect(),
            started: Instant::now(),
        }
    }

    /// Close what the program left open.
    pub fn reset(&mut self) {
        self.fds.retain(|fd, _| *fd < 5);
    }

    fn free_fd(&mut self, fd: Fd) -> u32 {
        let n = (5..).find(|n| !self.fds.contains_key(n)).expect("a free descriptor");
        self.fds.insert(n, fd);
        n
    }

    /// Give the program a connected stream: its descriptor.
    pub fn add_stream(&mut self, s: TcpStream) -> u32 {
        self.free_fd(Fd::Tcp(s))
    }

    /// The stream descriptor `fd` is.
    pub fn stream(&self, fd: u32) -> Option<&TcpStream> {
        match self.fds.get(&fd) {
            Some(Fd::Tcp(s)) => Some(s),
            _ => None,
        }
    }

    pub fn call(&mut self, memory: &mut Memory, index: u32, args: &[u64]) -> Result<u64, Trap> {
        let Some(call) = self.calls.get(index as usize).copied().flatten() else {
            return Err(Trap::Host("the module calls a function there is none of here".to_string()));
        };
        if let Call::proc_exit = call {
            return Err(Trap::Exit(args[0] as i32));
        }
        Ok(match self.run(&mut Mem(memory), call, args) {
            Ok(()) => 0,
            Err(e) => e.into(),
        })
    }

    /// Path `(at, n)` under directory `fd`, as the system takes it.
    fn path(&self, mem: &Mem, fd: u64, at: u64, n: u64) -> Result<PathBuf, u16> {
        let text = mem.text(at, n)?;
        match self.fds.get(&(fd as u32)) {
            Some(Fd::Given(base)) => Ok(PathBuf::from(format!("{base}{text}"))),
            Some(_) => Err(NOTDIR),
            None => Err(BADF),
        }
    }

    fn lists(&self) -> [Vec<Vec<u8>>; 2] {
        let line = |s: &str| [s.as_bytes(), &[0]].concat();
        [self.args.iter().map(|a| line(a)).collect(), self.env.iter().map(|(k, v)| line(&format!("{k}={v}"))).collect()]
    }

    fn write(&mut self, fd: u32, b: &[u8]) -> Result<usize, u16> {
        let sink = |to: &mut Option<Box<dyn Write + Send>>, own: &mut dyn Write| match to {
            Some(w) => w.write_all(b),
            None => own.write_all(b).and_then(|()| own.flush()),
        };
        match self.fds.get_mut(&fd).ok_or(BADF)? {
            Fd::Stdout => sink(&mut self.stdout, &mut io::stdout()),
            Fd::Stderr => sink(&mut self.stderr, &mut io::stderr()),
            Fd::File(f, _) => return f.write(b).map_err(|e| errno(&e)),
            Fd::Tcp(s) => return s.write(b).map_err(|e| tcp_errno(&e)),
            _ => return Err(BADF),
        }
        .map(|()| b.len())
        .map_err(|e| errno(&e))
    }

    fn read(&mut self, fd: u32, b: &mut [u8]) -> Result<usize, u16> {
        match self.fds.get_mut(&fd).ok_or(BADF)? {
            Fd::Stdin if self.stdin => io::stdin().read(b),
            Fd::Stdin => Ok(0),
            Fd::File(f, _) => f.read(b),
            Fd::Tcp(s) => return s.read(b).map_err(|e| tcp_errno(&e)),
            Fd::Dir(..) => return Err(31),
            _ => return Err(BADF),
        }
        .map_err(|e| errno(&e))
    }

    fn list(path: &Path) -> io::Result<Vec<(String, u8, u64)>> {
        let mut out = Vec::new();
        for name in [".", ".."] {
            let m = std::fs::metadata(path.join(name))?;
            out.push((name.to_string(), 3, identity(&m).1));
        }
        for e in std::fs::read_dir(path)? {
            let e = e?;
            let (kind, ino) = e.metadata().map_or((0, 0), |m| (kind(&m), identity(&m).1));
            out.push((e.file_name().to_string_lossy().into_owned(), kind, ino));
        }
        Ok(out)
    }

    #[allow(clippy::too_many_lines)]
    fn run(&mut self, mem: &mut Mem, call: Call, a: &[u64]) -> Done {
        let os = |r: io::Result<()>| r.map_err(|e| errno(&e));
        match call {
            Call::args_sizes_get | Call::environ_sizes_get => {
                let [args, env] = self.lists();
                let list = if let Call::args_sizes_get = call { args } else { env };
                mem.put_u32(a[0], list.len() as u32)?;
                mem.put_u32(a[1], list.iter().map(Vec::len).sum::<usize>() as u32)
            }
            Call::args_get | Call::environ_get => {
                let [args, env] = self.lists();
                let list = if let Call::args_get = call { args } else { env };
                let mut at = a[1];
                for (i, s) in list.iter().enumerate() {
                    mem.put_u32(a[0] + i as u64 * 4, at as u32)?;
                    mem.put(at, s)?;
                    at += s.len() as u64;
                }
                Ok(())
            }
            Call::clock_time_get => {
                let now = match a[0] as u32 {
                    0 => nanos(Ok(SystemTime::now())),
                    // Not from zero: a program may take that for "not set".
                    _ => self.started.elapsed().as_nanos() as u64 + 1_000_000_000,
                };
                mem.put_u64(a[2], now)
            }
            Call::random_get => {
                random(mem.bytes_mut(a[0], a[1])?);
                Ok(())
            }
            Call::sched_yield => {
                std::thread::yield_now();
                Ok(())
            }
            Call::poll_oneoff => {
                // Each descriptor is ready; without one, the shortest wait.
                let subs: Vec<(u64, u8, u64)> = (0..u64::from(a[2] as u32))
                    .map(|i| {
                        let s = a[0] + i * 48;
                        Ok((mem.u64(s)?, mem.bytes(s + 8, 1)?[0], mem.u64(s + 24)?))
                    })
                    .collect::<Result<_, u16>>()?;
                let ready = |kind: u8| kind != 0;
                let shortest = subs.iter().filter(|s| s.1 == 0).map(|s| s.2).min().unwrap_or(0);
                if !subs.iter().any(|s| ready(s.1)) {
                    std::thread::sleep(Duration::from_nanos(shortest));
                }
                let any = subs.iter().any(|s| ready(s.1));
                let mut n = 0;
                for (user, kind, ns) in subs {
                    if ready(kind) || !any && ns == shortest {
                        let mut e = [0; 32];
                        e[..8].copy_from_slice(&user.to_le_bytes());
                        e[10] = kind;
                        mem.put(a[1] + n * 32, &e)?;
                        n += 1;
                    }
                }
                mem.put_u32(a[3], n as u32)
            }
            Call::fd_close => self.fds.remove(&(a[0] as u32)).map(drop).ok_or(BADF),
            Call::fd_fdstat_get => {
                let (kind, append) = match self.fds.get(&(a[0] as u32)).ok_or(BADF)? {
                    Fd::Stdin if self.stdin && io::stdin().is_terminal() => (2, false),
                    Fd::Stdout if self.stdout.is_none() && io::stdout().is_terminal() => (2, false),
                    Fd::Stderr if self.stderr.is_none() && io::stderr().is_terminal() => (2, false),
                    Fd::Stdin | Fd::Stdout | Fd::Stderr => (0, false),
                    Fd::Given(_) | Fd::Dir(..) => (3, false),
                    Fd::File(_, append) => (4, *append),
                    Fd::Tcp(_) => (6, false),
                };
                let mut b = [0xff; 24];
                b[..8].copy_from_slice(&[kind, 0, append.into(), 0, 0, 0, 0, 0]);
                mem.put(a[1], &b)
            }
            Call::fd_filestat_get => match self.fds.get(&(a[0] as u32)).ok_or(BADF)? {
                Fd::File(f, _) => put_stat(mem, a[1], &f.metadata().map_err(|e| errno(&e))?),
                Fd::Dir(p, _) => put_stat(mem, a[1], &std::fs::metadata(p).map_err(|e| errno(&e))?),
                Fd::Given(_) => Err(NOTSUP),
                other => {
                    let mut b = [0; 64];
                    b[16] = if let Fd::Tcp(_) = other { 6 } else { 2 };
                    mem.put(a[1], &b)
                }
            },
            Call::fd_prestat_get => match self.fds.get(&(a[0] as u32)) {
                Some(Fd::Given(_)) => {
                    mem.put_u32(a[1], 0)?;
                    mem.put_u32(a[1] + 4, 1)
                }
                _ => Err(BADF),
            },
            Call::fd_prestat_dir_name => match self.fds.get(&(a[0] as u32)) {
                Some(Fd::Given(base)) => mem.put(a[1], if base.is_empty() { b"." } else { b"/" }),
                _ => Err(BADF),
            },
            Call::fd_write => {
                let mut n = 0;
                for (at, len) in mem.buffers(a[1], a[2])? {
                    let took = self.write(a[0] as u32, mem.bytes(at, len)?)?;
                    n += took as u32;
                    if took as u64 != len {
                        break;
                    }
                }
                mem.put_u32(a[3], n)
            }
            Call::fd_read => {
                let mut n = 0;
                for (at, len) in mem.buffers(a[1], a[2])? {
                    let got = self.read(a[0] as u32, mem.bytes_mut(at, len)?)?;
                    n += got as u32;
                    if got as u64 != len {
                        break;
                    }
                }
                mem.put_u32(a[3], n)
            }
            Call::fd_seek => {
                use std::io::{Seek, SeekFrom};
                let Fd::File(f, _) = self.fds.get_mut(&(a[0] as u32)).ok_or(BADF)? else { return Err(70) };
                let to = match a[2] as u32 {
                    0 => SeekFrom::Start(a[1]),
                    1 => SeekFrom::Current(a[1] as i64),
                    2 => SeekFrom::End(a[1] as i64),
                    _ => return Err(INVAL),
                };
                let at = f.seek(to).map_err(|e| errno(&e))?;
                mem.put_u64(a[3], at)
            }
            Call::fd_readdir => {
                let Fd::Dir(path, names) = self.fds.get_mut(&(a[0] as u32)).ok_or(BADF)? else { return Err(NOTDIR) };
                if names.is_none() || a[3] == 0 {
                    *names = Some(Self::list(path).map_err(|e| errno(&e))?);
                }
                let room = a[2] as u32 as usize;
                let mut out = Vec::new();
                for (i, (name, kind, ino)) in names.iter().flatten().enumerate().skip(a[3] as usize) {
                    out.extend_from_slice(&(i as u64 + 1).to_le_bytes());
                    out.extend_from_slice(&ino.to_le_bytes());
                    out.extend_from_slice(&(name.len() as u32).to_le_bytes());
                    out.extend_from_slice(&u32::from(*kind).to_le_bytes());
                    out.extend_from_slice(name.as_bytes());
                    if out.len() >= room {
                        break;
                    }
                }
                out.truncate(room);
                mem.put(a[1], &out)?;
                mem.put_u32(a[4], out.len() as u32)
            }
            Call::path_create_directory => os(std::fs::create_dir(self.path(mem, a[0], a[1], a[2])?)),
            Call::path_remove_directory => os(std::fs::remove_dir(self.path(mem, a[0], a[1], a[2])?)),
            Call::path_unlink_file => os(std::fs::remove_file(self.path(mem, a[0], a[1], a[2])?)),
            Call::path_rename => os(std::fs::rename(self.path(mem, a[0], a[1], a[2])?, self.path(mem, a[3], a[4], a[5])?)),
            Call::path_symlink => os(symlink(mem.text(a[0], a[1])?, &self.path(mem, a[2], a[3], a[4])?)),
            Call::path_readlink => {
                let to = std::fs::read_link(self.path(mem, a[0], a[1], a[2])?).map_err(|e| errno(&e))?;
                let to = to.to_string_lossy();
                let n = to.len().min(a[4] as u32 as usize);
                mem.put(a[3], &to.as_bytes()[..n])?;
                mem.put_u32(a[5], n as u32)
            }
            Call::path_filestat_get => {
                let path = self.path(mem, a[0], a[2], a[3])?;
                let m = if a[1] & 1 != 0 { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) };
                put_stat(mem, a[4], &m.map_err(|e| errno(&e))?)
            }
            Call::path_open => {
                let path = self.path(mem, a[0], a[2], a[3])?;
                let (oflags, rights, flags) = (a[4], a[5], a[7]);
                if a[1] & 1 == 0 && path.is_symlink() {
                    return Err(32);
                }
                let is_dir = path.is_dir();
                if oflags & 2 != 0 && !is_dir {
                    return Err(if path.exists() { NOTDIR } else { 44 });
                }
                let (read, write, append) = (rights & 2 != 0, rights & 64 != 0, flags & 1 != 0);
                let fd = if is_dir {
                    if oflags & 5 == 5 {
                        return Err(20);
                    }
                    if write && oflags & 2 == 0 {
                        return Err(31);
                    }
                    Fd::Dir(path, None)
                } else {
                    let mut o = OpenOptions::new();
                    o.read(read).write(write && !append).append(append);
                    o.create(oflags & 1 != 0).create_new(oflags & 5 == 5).truncate(oflags & 8 != 0 && !append);
                    let f = o.open(&path).map_err(|e| errno(&e))?;
                    if oflags & 8 != 0 && append {
                        os(f.set_len(0))?;
                    }
                    Fd::File(f, append)
                };
                let n = self.free_fd(fd);
                mem.put_u32(a[8], n)
            }
            Call::proc_exit => Ok(()),
        }
    }
}

//! The program's standard output or error, kept for the DAP client: it
//! writes to this process's own, where the protocol's messages go.
use std::fs::File;
use std::io::{self, Read};
use std::sync::atomic::{AtomicU32, Ordering};

/// Standard output or error, by its C descriptor.
#[derive(Clone, Copy)]
pub enum Stream {
    Out = 1,
    Err = 2,
}

/// A stream of this process that goes to a file while this lives.
pub struct Capture {
    stream: Stream,
    /// The file, read from where the last [`Self::take`] ended.
    written: File,
    /// Where the stream went.
    before: File,
}

impl Capture {
    pub fn new(stream: Stream) -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("coil-debug-{}-{n}", std::process::id()));
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let to = options.open(&path)?;
        let written = File::open(&path);
        // Gone once both handles are closed.
        let _ = std::fs::remove_file(&path);
        let before = sys::current(stream)?;
        sys::point(stream, &to)?;
        Ok(Self { stream, written: written?, before })
    }

    /// Where the stream went before.
    pub fn before(&self) -> io::Result<File> {
        self.before.try_clone()
    }

    /// What was written since the last call.
    pub fn take(&mut self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let _ = self.written.read_to_end(&mut bytes);
        bytes
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = sys::point(self.stream, &self.before);
    }
}

#[cfg(unix)]
mod sys {
    use super::Stream;
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsFd, AsRawFd};

    unsafe extern "C" {
        fn dup2(from: std::ffi::c_int, to: std::ffi::c_int) -> std::ffi::c_int;
    }

    pub fn current(stream: Stream) -> io::Result<File> {
        match stream {
            Stream::Out => io::stdout().as_fd().try_clone_to_owned(),
            Stream::Err => io::stderr().as_fd().try_clone_to_owned(),
        }
        .map(File::from)
    }

    pub fn point(stream: Stream, to: &File) -> io::Result<()> {
        // SAFETY: two open descriptors.
        match unsafe { dup2(to.as_raw_fd(), stream as i32) } {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
}

/// Windows has the stream twice: the process's handle, and the C library's
/// descriptor, which a C function the program calls writes to.
#[cfg(windows)]
mod sys {
    use super::Stream;
    use std::ffi::{c_int, c_void};
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{AsHandle, IntoRawHandle};

    unsafe extern "system" {
        fn SetStdHandle(which: u32, handle: *mut c_void) -> c_int;
    }
    unsafe extern "C" {
        fn _open_osfhandle(handle: isize, flags: c_int) -> c_int;
        fn _dup2(from: c_int, to: c_int) -> c_int;
        fn _close(fd: c_int) -> c_int;
    }

    pub fn current(stream: Stream) -> io::Result<File> {
        match stream {
            Stream::Out => io::stdout().as_handle().try_clone_to_owned(),
            Stream::Err => io::stderr().as_handle().try_clone_to_owned(),
        }
        .map(File::from)
    }

    pub fn point(stream: Stream, to: &File) -> io::Result<()> {
        // `STD_OUTPUT_HANDLE` and `STD_ERROR_HANDLE`.
        let which = match stream {
            Stream::Out => -11i32,
            Stream::Err => -12i32,
        };
        // Each keeps a handle of its own.
        let (std, c) = (to.try_clone()?.into_raw_handle(), to.try_clone()?.into_raw_handle());
        // SAFETY: open handles, which the process and the C library take over.
        unsafe {
            if SetStdHandle(which as u32, std) == 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = _open_osfhandle(c as isize, 0);
            if fd != -1 {
                _dup2(fd, stream as c_int);
                _close(fd);
            }
        }
        Ok(())
    }
}

//! A file mapped by a test case's process (`coil run --test-state FILE`) for
//! `coil test` to read: its first 32-bit word is 1 once the program starts,
//! and the others are the hits of its coverage probes. What the case writes
//! is in the file however the process ends, a crash or a kill included.
use std::fs::OpenOptions;
use std::io::{Error, Result};
use std::path::Path;

/// `path`, mapped for reading and writing until the process ends.
pub fn map(path: &Path) -> Result<*mut u32> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let len = usize::try_from(file.metadata()?.len()).map_err(Error::other)?;
    if len == 0 {
        return Err(Error::other("the file is empty"));
    }
    view(&file, len)
}

#[cfg(unix)]
fn view(file: &std::fs::File, len: usize) -> Result<*mut u32> {
    use std::os::fd::AsRawFd;
    // SAFETY: a new shared mapping of an open file, nowhere in particular.
    let at = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, file.as_raw_fd(), 0) };
    match at == libc::MAP_FAILED {
        true => Err(Error::last_os_error()),
        false => Ok(at.cast()),
    }
}

#[cfg(windows)]
fn view(file: &std::fs::File, len: usize) -> Result<*mut u32> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileMappingW(file: *mut c_void, security: *const c_void, protect: u32, high: u32, low: u32, name: *const u16) -> *mut c_void;
        fn MapViewOfFile(mapping: *mut c_void, access: u32, high: u32, low: u32, len: usize) -> *mut c_void;
    }
    const PAGE_READWRITE: u32 = 4;
    const FILE_MAP_WRITE: u32 = 2;
    // SAFETY: a mapping of all of an open file, and a view of it.
    let at = unsafe {
        let mapping = CreateFileMappingW(file.as_raw_handle(), std::ptr::null(), PAGE_READWRITE, 0, 0, std::ptr::null());
        if mapping.is_null() {
            return Err(Error::last_os_error());
        }
        MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, len)
    };
    match at.is_null() {
        true => Err(Error::last_os_error()),
        false => Ok(at.cast()),
    }
}

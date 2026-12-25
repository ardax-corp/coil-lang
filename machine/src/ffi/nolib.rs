//! The library handle on targets without dynamic libraries (wasm): nothing
//! opens. A library linked into the module (`coil package --link-static`,
//! the C library) is [`Library::linked`]: its functions come from the
//! table of linked functions packaging wrote (#3515).

use std::fmt;

const NO_FFI: &str = "FFI is not available on this platform (no dynamic libraries)";

/// Error from [`Library::new`]: never opens anything.
#[derive(Debug)]
pub struct NoDynamicLibraries;

impl fmt::Display for NoDynamicLibraries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(NO_FFI)
    }
}

/// A library linked into the module; none can be opened.
#[derive(Debug)]
pub struct Library(());

impl Library {
    /// # Safety
    /// Always fails; `unsafe` only to match `libloading::Library::new`.
    pub unsafe fn new<P>(_path: P) -> Result<Self, NoDynamicLibraries> {
        Err(NoDynamicLibraries)
    }

    /// A library linked into the module, whose functions the table of
    /// linked functions holds.
    pub(crate) fn linked() -> Self {
        Library(())
    }
}

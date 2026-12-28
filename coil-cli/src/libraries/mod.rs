//! The C libraries a program names: which one a name means, and whether
//! this process may open it.

mod gate;
mod names;
#[cfg(not(target_family = "wasm"))]
mod resolve;

pub use gate::DloadGate;
pub use names::{DLOAD_PRODUCTION_STEMS, dload_request_stem, is_libc_alias, platform_shared_lib_filename};
#[cfg(not(target_family = "wasm"))]
pub use resolve::{OpenLibraries, resolve_library};

/// Why a library or a function in it cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryError {
    NotFound { name: String, tried: Vec<String>, detail: String },
    /// Its file is not one the program may open ([`DloadGate`]).
    Denied { name: String, stem: String, reason: String },
    SymbolNotFound { name: String },
}

impl std::fmt::Display for LibraryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SymbolNotFound { name } => write!(f, "FFI symbol `{name}` not found in library"),
            Self::NotFound { name, tried, detail } if tried.is_empty() && !detail.is_empty() => write!(f, "FFI library `{name}` not found: {detail}"),
            Self::NotFound { name, tried, .. } => write!(f, "FFI library `{name}` not found (tried: {})", tried.join(", ")),
            Self::Denied { name, stem, reason } => write!(f, "FFI library `{name}` (stem `{stem}`) denied: {reason}"),
        }
    }
}

impl std::error::Error for LibraryError {}

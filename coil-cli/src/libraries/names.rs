//! What the names a program gives C libraries mean.

use std::path::Path;

/// Strip a known shared-library suffix and optional `lib` prefix, yielding a stem.
///
/// Examples: `libsum.so` → `sum`, `sum.dll` → `sum`, `libc.so.6` → `c`.
pub(crate) fn library_stem(name: &str) -> String {
    let mut stem = name.to_string();

    // `.so.<version>` (e.g. libc.so.6) before plain `.so`.
    if let Some(idx) = stem.find(".so.") {
        stem.truncate(idx);
    } else if let Some(stripped) = stem.strip_suffix(".so") {
        stem = stripped.to_string();
    } else if let Some(stripped) = stem.strip_suffix(".dylib") {
        stem = stripped.to_string();
    } else if let Some(stripped) = stem.strip_suffix(".dll") {
        stem = stripped.to_string();
    }

    if let Some(stripped) = stem.strip_prefix("lib") {
        // Keep bare names like `lib` itself.
        if !stripped.is_empty() {
            stem = stripped.to_string();
        }
    }
    stem
}

/// First-party package stems. Named for docs and tests; grants no dload privilege.
pub const DLOAD_PRODUCTION_STEMS: &[&str] = &["crypto", "tls", "regex", "time"];

/// Filename stem for the dload gate (`/abs/libfoo.so` → `foo`).
pub fn dload_request_stem(name: &str) -> String {
    let file = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    library_stem(file)
}

/// Whether `name` (or its stem) refers to the C standard library.
pub fn is_libc_alias(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "c" | "libc" | "libc.so.6" | "libsystem" | "libsystem.b.dylib" | "ucrtbase" | "msvcrt"
    ) || {
        let stem = library_stem(&lower);
        matches!(
            stem.as_str(),
            "c" | "system" | "system.b" | "ucrtbase" | "msvcrt"
        )
    }
}

/// Filename of a shared library for stem `name` on this platform
/// (`libsum.so` / `libsum.dylib` / `sum.dll`).
pub fn platform_shared_lib_filename(stem: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        format!("{stem}.dll")
    }
    #[cfg(target_os = "macos")]
    {
        format!("lib{stem}.dylib")
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        format!("lib{stem}.so")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_stem_strips_so_and_lib_prefix() {
        assert_eq!(library_stem("libsum.so"), "sum");
        assert_eq!(library_stem("sum.so"), "sum");
        assert_eq!(library_stem("libc.so.6"), "c");
        assert_eq!(library_stem("sum"), "sum");
    }

    #[test]
    fn library_stem_strips_dylib_and_dll() {
        assert_eq!(library_stem("libsum.dylib"), "sum");
        assert_eq!(library_stem("sum.dll"), "sum");
        assert_eq!(library_stem("libsum.dll"), "sum");
    }
}

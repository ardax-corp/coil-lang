//! The program `coil package --no-aot` appended to this executable.

use std::path::{Path, PathBuf};
use std::process::exit;

use common::{
    ARCHIVE_VERSION, NativeLock, PackageTrailer, archive_version_compatible, default_natives_root, embedded_archive_slice, format_archive_version,
    read_embedded_native_lock, read_package_trailer,
};
use crate::libraries::{DloadGate, OpenLibraries};

/// Natives-cache directories that hold a lock entry's library (size checked).
///
/// A library may also sit beside the executable or in `lib/` there; one found
/// nowhere fails at its `dload`. Getting the files in place is up to the user.
fn native_cache_dirs(lock: &NativeLock) -> Vec<PathBuf> {
    let root = default_natives_root();
    let mut dirs = Vec::new();
    for entry in &lock.entries {
        let path = NativeLock::entry_cache_path(&root, entry);
        let dir = NativeLock::entry_cache_dir(&root, entry);
        let cached = std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == entry.size);
        if cached && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The package's `dload` gate, with the natives-cache directories its lock
/// names pushed to `search`; exits on a lock for another host.
fn native_lock_start(data: &[u8], trailer: PackageTrailer, search: &mut Vec<PathBuf>) -> Option<DloadGate> {
    match read_embedded_native_lock(data, trailer) {
        Ok(Some(lock)) if !lock.entries.is_empty() => {
            if lock.os != std::env::consts::OS || lock.arch != std::env::consts::ARCH {
                eprintln!(
                    "error: native lock is for {}-{}, this host is {}-{}",
                    lock.os,
                    lock.arch,
                    std::env::consts::OS,
                    std::env::consts::ARCH
                );
                exit(1);
            }
            search.extend(native_cache_dirs(&lock));
            let pins: Vec<(String, String)> = lock
                .entries
                .iter()
                .map(|e| (e.stem.clone(), e.sha256.clone()))
                .collect();
            Some(DloadGate::from_consumer(&pins))
        }
        Ok(_) => None,
        Err(e) => {
            eprintln!("error: corrupt native lock: {e}");
            exit(1);
        }
    }
}

/// A program on the runtime written in Coil that `coil package --no-aot`
/// appended to this executable.
pub struct EmbeddedImage {
    /// Its compiled code.
    pub code: Vec<u8>,
    /// The C libraries its native lock pins, from the natives cache, beside
    /// the executable or in its `lib/`.
    pub libraries: OpenLibraries,
}

/// The compiled program appended to this executable (`is_code` tells one
/// from an archive). `Ok(None)`: there is none; `Err`: it cannot start.
pub fn embedded_image(is_code: impl FnOnce(&[u8]) -> bool) -> Result<Option<EmbeddedImage>, String> {
    let Some(exe) = std::env::current_exe().ok() else { return Ok(None) };
    let Some(data) = std::fs::read(&exe).ok() else { return Ok(None) };
    let Some(trailer) = read_package_trailer(&data) else { return Ok(None) };
    let Some(code) = embedded_archive_slice(&data, trailer).filter(|code| is_code(code)) else { return Ok(None) };
    check_package_version(trailer)?;
    let mut search = Vec::new();
    let gate = native_lock_start(&data, trailer, &mut search).unwrap_or_else(DloadGate::deny_all);
    search.extend(beside(&exe));
    Ok(Some(EmbeddedImage { code: code.to_vec(), libraries: OpenLibraries::new(gate, None, search) }))
}

/// Where a packaged executable finds libraries that ship with it.
fn beside(exe: &Path) -> Vec<PathBuf> {
    exe.parent().map_or_else(Vec::new, |dir| vec![dir.to_path_buf(), dir.join("lib")])
}

/// Whether this runner reads packages of `trailer`'s version.
fn check_package_version(trailer: PackageTrailer) -> Result<(), String> {
    if archive_version_compatible(trailer.archive_version, ARCHIVE_VERSION) {
        return Ok(());
    }
    Err(format!(
        "embedded archive version {} does not match this runner ({}); rebuild with `coil package`",
        format_archive_version(trailer.archive_version),
        format_archive_version(ARCHIVE_VERSION)
    ))
}

//! The code cache: compiling a program's MIR to machine code costs far more
//! than anything else at start, and its result only depends on that MIR, so
//! `coil FILE` and `coil run` keep it in `~/.cache/coil/code` (see
//! `docs/internals/native.md`, "Code cache"). The bytes are
//! `coil_native`'s code images.
//!
//! An entry's name is a sha256 of the MIR section, the compiler build, this
//! host's target and CPU features, and every `COIL_*` variable, so a hit is
//! exactly the code a compile would make here. Entries are written to a
//! temporary file and renamed, so a concurrent run sees a whole entry or none.
//!
//! Beside the entries, one file holds single functions
//! ([`coil_native::FuncCache`]): a program with no entry of its own still
//! finds the runtime's there, and what an edit left as it was. Two runs that
//! write it at once keep one's additions; the other's are compiled again.

use std::path::{Path, PathBuf};

use coil_native::FuncCache;
use compiler::comptime_cache::user_cache_root;
use sha2::{Digest, Sha256};

use crate::build_cache::{MAX_ENTRIES, hex, keep_newest};

/// Bump when what a key covers changes.
const FORMAT: u64 = 1;

const EXT: &str = "code";

/// The files of single functions, one for each compiler build and host.
const FUNCS_EXT: &str = "funcs";

/// How many of those stay: each can be some megabytes.
const FUNCS_KEPT: usize = 3;

/// `code` in the user cache root.
pub fn dir() -> Option<PathBuf> {
    Some(user_cache_root()?.join("code"))
}

/// The key of the code for `section`, a program's MIR section.
pub fn key(section: &[u8]) -> Option<String> {
    key_of(b"", section)
}

/// The key of the module that runs the archive `archive` on the runtime
/// written in Coil, in this process (`--runtime coil`): the runtime's source
/// is part of the compiler build, the memory strategy and its hooks part of
/// the archive.
pub fn coil_key(archive: &[u8]) -> Option<String> {
    key_of(b"coil-runtime", archive)
}

fn key_of(kind: &[u8], section: &[u8]) -> Option<String> {
    let mut h = Sha256::new();
    let mut part = |bytes: &[u8]| {
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    };
    part(&FORMAT.to_le_bytes());
    if !kind.is_empty() {
        part(kind);
    }
    part(coil_build_id::BUILD_ID.as_bytes());
    part(coil_native::image_fingerprint().ok()?.as_bytes());
    part(section);
    let mut vars: Vec<(String, String)> = std::env::vars().filter(|(k, _)| k.starts_with("COIL_")).collect();
    vars.sort();
    for (k, v) in vars {
        part(k.as_bytes());
        part(v.as_bytes());
    }
    Some(hex(&h.finalize()))
}

/// The image stored for `key`.
pub fn load(dir: &Path, key: &str) -> Option<Vec<u8>> {
    let path = dir.join(format!("{key}.{EXT}"));
    let bytes = std::fs::read(&path).ok()?;
    // Recently used entries survive pruning.
    if let Ok(f) = std::fs::File::options().append(true).open(&path) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
    Some(bytes)
}

/// Forget the entry for `key`, which did not load.
pub fn remove(dir: &Path, key: &str) {
    let _ = std::fs::remove_file(dir.join(format!("{key}.{EXT}")));
}

fn funcs_path(dir: &Path) -> Option<PathBuf> {
    let mut h = Sha256::new();
    h.update(FORMAT.to_le_bytes());
    h.update(coil_build_id::BUILD_ID.as_bytes());
    h.update(coil_native::image_fingerprint().ok()?.as_bytes());
    Some(dir.join(format!("{}.{FUNCS_EXT}", hex(&h.finalize()))))
}

/// The functions kept for this build of coil and this host.
pub fn load_functions(dir: &Path) -> FuncCache {
    let bytes = funcs_path(dir).and_then(|path| std::fs::read(path).ok());
    bytes.map(FuncCache::decode).unwrap_or_default()
}

/// Keep what a compile added to `functions`.
pub fn store_functions(dir: &Path, functions: &FuncCache) -> std::io::Result<()> {
    let (Some(path), Some(bytes)) = (funcs_path(dir), functions.encode()) else { return Ok(()) };
    write(dir, &path, &bytes)?;
    prune(dir, FUNCS_EXT, FUNCS_KEPT);
    Ok(())
}

/// Keep `image` for `key`.
pub fn store(dir: &Path, key: &str, image: &[u8]) -> std::io::Result<()> {
    write(dir, &dir.join(format!("{key}.{EXT}")), image)?;
    prune(dir, EXT, MAX_ENTRIES);
    Ok(())
}

/// Put `bytes` in `path`, a file of `dir`, at once. The directory is the
/// user's alone: what is in it runs as machine code.
fn write(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn prune(dir: &Path, ext: &str, keep: usize) {
    let Ok(read) = std::fs::read_dir(dir) else { return };
    let entries = read
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == ext))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .collect();
    keep_newest(entries, keep);
}

//! The bodies of the runtime written in Coil, for `--runtime coil`
//! (docs/internals/coil-runtime-aot.md, "The runtime's own compile").
//!
//! They are the same for every program, and compiling them costs more than
//! most programs do. So the runtime compiles as a program of its own, and
//! its MIR is kept in `~/.cache/coil/runtime`. An entry's name is a sha256
//! of the compiler build, which has the runtime's source, and the target,
//! which is all its MIR depends on: no flag of the program's reaches it. A strategy with
//! hooks of its own turns their calls on in the source
//! (`compiler::macros::set_rt_strategy`), so it has an entry of its own, and
//! so does a library.
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use compiler::native_mir::{self, MirInst, NativeBody, archive};
use sha2::{Digest, Sha256};

use crate::build_cache::hex;
use crate::target::Target;

/// Bump when what a key covers changes.
const FORMAT: u64 = 2;

/// Entries kept, the newest: one per target built for, and a few builds.
const MAX_ENTRIES: usize = 16;

/// The runtime's bodies for `target`, with labels from `first_label` up, so
/// they join a program's under `memory`. They call its strategy's `hooks`.
/// A `library`'s host may map the heap's chunks.
pub(super) fn bodies(target: Target, first_label: u32, memory: common::MemoryStrategy, hooks: &[&str], library: bool) -> Result<Vec<NativeBody>, String> {
    compiler::macros::set_rt_strategy(memory, hooks, library);
    let cached = cache_file(target);
    let read = || cached.as_deref().and_then(read);
    let mut bodies = match read_ahead(cached.as_deref()).or_else(read) {
        Some(bodies) => bodies,
        None => {
            // One process compiles it; the others that miss at the same
            // time wait for its entry instead of each compiling their own.
            let _lock = cached.as_deref().and_then(lock);
            match read() {
                Some(bodies) => bodies,
                None => {
                    let bodies = compile(target)?;
                    if let Some(path) = &cached {
                        // Without a place to keep it, each package compiles it.
                        let _ = store(path, &archive::encode(&bodies, &Default::default(), &[]));
                    }
                    bodies
                }
            }
        }
    };
    for body in &mut bodies {
        shift_labels(body, first_label);
    }
    Ok(bodies)
}

/// The entry kept at `entry`, else the one this `coil` carries.
fn read(entry: &Path) -> Option<Vec<NativeBody>> {
    let decode = |bytes: Vec<u8>| archive::decode(&bytes).ok().map(|(bodies, _)| bodies);
    std::fs::read(entry).ok().and_then(decode).or_else(|| decode(carried(&std::env::current_exe().ok()?, &name_of(entry))?))
}

/// The end of what [`write_carried`] makes, after its length.
const CARRIED_MAGIC: &[u8; 8] = b"COILMIR\x01";

/// An entry's name in what a `coil` carries, which is of one length.
fn name_of(entry: &Path) -> String {
    entry.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

/// Write the runtime a program of this host takes to `out`, for
/// `scripts/embed_runtime.py` to append to this `coil`: a release carries
/// it, as compiling it is seconds of a first run.
pub fn write_carried(out: &Path) -> Result<(), String> {
    let target = Target::host().ok_or("this host has no native target")?;
    compiler::macros::set_rt_strategy(common::MemoryStrategy::Counting, &[], false);
    let name = entry_name(target);
    let mut bytes = name.into_bytes();
    bytes.extend_from_slice(&archive::encode(&compile(target)?, &Default::default(), &[]));
    let len = bytes.len() as u64;
    bytes.extend_from_slice(&len.to_le_bytes());
    bytes.extend_from_slice(CARRIED_MAGIC);
    std::fs::write(out, bytes).map_err(|e| format!("cannot write `{}`: {e}", out.display()))
}

/// The entry `name` at the end of `exe`, before the Rust runtime there
/// ([`super::RUNTIME_MAGIC`]) when it has that too.
fn carried(exe: &Path, name: &str) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(exe).ok()?;
    let mut end = f.metadata().ok()?.len();
    // Where what ends at `end` with `magic` starts, and its length.
    let mut part = |end: u64, magic: &[u8; 8]| -> Option<(u64, u64)> {
        let mut tail = [0u8; 16];
        f.seek(SeekFrom::Start(end.checked_sub(16)?)).ok()?;
        f.read_exact(&mut tail).ok()?;
        let len = u64::from_le_bytes(tail[..8].try_into().ok()?);
        (tail[8..] == *magic).then_some(())?;
        Some(((end - 16).checked_sub(len)?, len))
    };
    if let Some((start, _)) = part(end, super::RUNTIME_MAGIC) {
        end = start;
    }
    let (start, len) = part(end, CARRIED_MAGIC)?;
    let mut bytes = vec![0; usize::try_from(len).ok()?];
    f.seek(SeekFrom::Start(start)).ok()?;
    f.read_exact(&mut bytes).ok()?;
    bytes.starts_with(name.as_bytes()).then(|| bytes.split_off(name.len()))
}

/// What [`start_reading`] reads, and the entry it is.
type Reading = (PathBuf, std::thread::JoinHandle<Option<Vec<NativeBody>>>);

static READING: Mutex<Option<Reading>> = Mutex::new(None);

/// Read the runtime most programs of this host take while the program's
/// front end runs: [`bodies`] waits for less.
pub(super) fn start_reading(target: Target) {
    compiler::macros::set_rt_strategy(common::MemoryStrategy::Counting, &[], false);
    let Some(entry) = cache_file(target) else { return };
    let path = entry.clone();
    if let Ok(thread) = std::thread::Builder::new().name("coil-runtime".into()).spawn(move || read(&path)) {
        *READING.lock().unwrap_or_else(|e| e.into_inner()) = Some((entry, thread));
    }
}

/// What [`start_reading`] read, when that was `entry`.
fn read_ahead(entry: Option<&Path>) -> Option<Vec<NativeBody>> {
    let (path, thread) = READING.lock().unwrap_or_else(|e| e.into_inner()).take()?;
    if Some(path.as_path()) != entry {
        return None;
    }
    thread.join().ok()?
}

/// Compile the runtime with an empty program, always optimized.
fn compile(target: Target) -> Result<Vec<NativeBody>, String> {
    native_mir::without_native_capture(|| {
        let mut pipeline = compiler::Pipeline::new();
        let mut grants = compiler::HostGrants::deny_all();
        grants.target = target.facts_triple();
        pipeline.set_host_grants(grants);
        pipeline.set_memory(common::MemoryStrategy::Counting);
        pipeline.set_runs_mir();
        native_mir::start_native_capture();
        native_mir::set_coil_runtime(true);
        let compiled = pipeline.compile_src("fn main() {}\n");
        let mut bodies = native_mir::take_native_capture();
        compiled.map_err(|_| "the runtime written in Coil does not compile".to_string())?;
        bodies.retain(|b| common::is_runtime_body(&b.name));
        // Its positions are in its own source, which no program shows.
        for f in bodies.iter_mut().map(|b| &mut b.mir) {
            f.value_locs.clear();
            f.op_locs.clear();
            f.term_locs.clear();
        }
        Ok(bodies)
    })
}

/// The runtime's bodies name each other in direct calls only.
fn shift_labels(body: &mut NativeBody, by: u32) {
    if let Some(l) = &mut body.entry {
        l.0 += by;
    }
    body.mir.tail_targets = body.mir.tail_targets.iter().map(|l| native_mir::Label(l.0 + by)).collect();
    for inst in body.mir.blocks.iter_mut().flat_map(|b| &mut b.insts) {
        if let MirInst::Call { target, .. } = inst {
            target.0 += by;
        }
    }
}

fn cache_file(target: Target) -> Option<PathBuf> {
    Some(compiler::comptime_cache::user_cache_root()?.join("runtime").join(format!("{}.mir", entry_name(target))))
}

/// The name of the entry for `target` and what
/// [`compiler::macros::set_rt_strategy`] set.
fn entry_name(target: Target) -> String {
    let mut h = Sha256::new();
    let flags = compiler::macros::rt_flags().join(" ");
    for part in [&FORMAT.to_le_bytes(), coil_build_id::BUILD_ID.as_bytes(), flags.as_bytes(), target.facts_triple().unwrap_or_default().as_bytes(), target.backend_triple().unwrap_or_default().as_bytes()] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part);
    }
    hex(&h.finalize())
}

/// An exclusive lock beside the entry at `path`, held until it is dropped.
/// Without one (no place to write, or no file locks) nothing waits.
fn lock(path: &Path) -> Option<std::fs::File> {
    std::fs::create_dir_all(path.parent()?).ok()?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path.with_extension("lock")).ok()?;
    file.lock().ok()?;
    Some(file)
}

/// Write `bytes` to `path` whole, and drop the oldest entries beside it.
fn store(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "mir"))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .collect();
    entries.sort();
    for (_, p) in entries.iter().rev().skip(MAX_ENTRIES) {
        let _ = std::fs::remove_file(p);
        let _ = std::fs::remove_file(p.with_extension("lock"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `coil` carries the runtime with and without the Rust one after it,
    /// and gives it out by its name only.
    #[test]
    fn a_carried_runtime_is_found_by_name() {
        let exe = std::env::temp_dir().join(format!("coil_carried_{}", std::process::id()));
        let part = |bytes: &[u8], magic: &[u8; 8]| [bytes, &(bytes.len() as u64).to_le_bytes(), magic].concat();
        let find = |bytes: &[u8], name: &str| {
            std::fs::write(&exe, bytes).unwrap();
            carried(&exe, name)
        };
        let plain = b"the compiler, itself".to_vec();
        let with = [plain.clone(), part(b"name1234mir", CARRIED_MAGIC)].concat();
        let both = [with.clone(), part(b"objects", super::super::RUNTIME_MAGIC)].concat();
        let rust = [plain.clone(), part(b"objects", super::super::RUNTIME_MAGIC)].concat();
        assert_eq!(find(&with, "name1234").as_deref(), Some(&b"mir"[..]));
        assert_eq!(find(&both, "name1234").as_deref(), Some(&b"mir"[..]));
        assert_eq!(find(&both, "name9999"), None);
        for none in [&plain, &rust, &with[with.len() - 20..].to_vec(), &Vec::new()] {
            assert_eq!(find(none, "name1234"), None);
        }
        let _ = std::fs::remove_file(&exe);
    }
}

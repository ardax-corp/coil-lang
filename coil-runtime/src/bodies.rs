//! The bodies of the runtime written in Coil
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
use std::sync::{Mutex, OnceLock};

use compiler::native_mir::{self, MirInst, NativeBody, archive};
use sha2::{Digest, Sha256};

/// The triple `coil` itself was built for.
pub const HOST_TRIPLE: &str = if cfg!(all(target_arch = "x86_64", target_os = "linux", target_env = "musl")) {
    "x86_64-unknown-linux-musl"
} else if cfg!(all(target_arch = "aarch64", target_os = "linux", target_env = "musl")) {
    "aarch64-unknown-linux-musl"
} else if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
    "x86_64-unknown-linux-gnu"
} else if cfg!(all(target_arch = "aarch64", target_os = "linux")) {
    "aarch64-unknown-linux-gnu"
} else if cfg!(all(target_arch = "x86_64", target_os = "macos")) {
    "x86_64-apple-darwin"
} else if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
    "aarch64-apple-darwin"
} else if cfg!(all(target_arch = "x86_64", windows, target_env = "msvc")) {
    "x86_64-pc-windows-msvc"
} else if cfg!(all(target_arch = "x86_64", windows)) {
    "x86_64-pc-windows-gnu"
} else if cfg!(all(target_arch = "wasm32", target_os = "wasi")) {
    "wasm32-wasip1"
} else {
    ""
};

/// What the runtime is compiled for: the triple of the backend, and the one
/// `comptime if` and `target::` calls read their facts from (`None`: the
/// host).
#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub triple: &'static str,
    pub facts: Option<&'static str>,
}

/// Bump when what a key covers changes.
const FORMAT: u64 = 2;

/// Entries kept, the newest: one per target built for, and a few builds.
const MAX_ENTRIES: usize = 16;

/// The runtime's bodies for `target`, with labels from `first_label` up, so
/// they join a program's under `memory`. They call its strategy's `hooks`.
/// A `library`'s host may map the heap's chunks.
pub fn bodies(target: Target, first_label: u32, memory: common::MemoryStrategy, hooks: &[&str], library: bool) -> Result<Vec<NativeBody>, String> {
    compiler::macros::set_rt_strategy(memory, hooks, library);
    let cached = cache_file(target);
    let read = || read(cached.as_deref(), &entry_name(target));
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

/// The entry `name` kept at `path`, else the one this `coil` carries.
fn read(path: Option<&Path>, name: &str) -> Option<Vec<NativeBody>> {
    let decode = |bytes: Vec<u8>| archive::decode(&bytes).ok().map(|(bodies, _)| bodies);
    path.and_then(|p| std::fs::read(p).ok()).and_then(decode).or_else(|| decode(carried(name)?))
}

/// The end of what [`write_carried`] makes, after its length.
const CARRIED_MAGIC: &[u8; 8] = b"COILMIR\x01";

/// Write the runtimes programs take to `out`, for `scripts/embed_runtime.py`
/// to put into this `coil`: a release carries them, as compiling one is
/// seconds of a first run. A native `coil` carries `host`'s and the one it
/// computes with at compile time; `coil` built for wasm, which has no
/// cache, the one of each memory strategy.
pub fn write_carried(host: Target, out: &Path) -> Result<(), String> {
    use common::MemoryStrategy as M;
    let entries: &[(Target, M)] = if cfg!(target_family = "wasm") {
        &[(INSIDE, M::Counting), (INSIDE, M::Arena), (INSIDE, M::MarkSweep), (INSIDE, M::NoFree)]
    } else {
        &[(host, M::Counting), (INSIDE, M::Counting)]
    };
    let mut bytes = Vec::new();
    for &(target, memory) in entries {
        compiler::macros::set_rt_strategy(memory, &[], false);
        let at = bytes.len();
        bytes.extend_from_slice(entry_name(target).as_bytes());
        bytes.extend_from_slice(&archive::encode(&compile(target)?, &Default::default(), &[]));
        let len = (bytes.len() - at) as u64;
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(CARRIED_MAGIC);
    }
    std::fs::write(out, bytes).map_err(|e| format!("cannot write `{}`: {e}", out.display()))
}

/// The entry `name` this `coil` carries: its file ends with them.
#[cfg(not(target_family = "wasm"))]
fn carried(name: &str) -> Option<Vec<u8>> {
    find(std::fs::File::open(std::env::current_exe().ok()?).ok()?, name)
}

/// Where `scripts/embed_runtime.py` put them in a wasm `coil`, which cannot
/// read its own file: the script finds the two marks, and writes an address
/// and a length after them.
#[cfg(target_family = "wasm")]
#[used]
static CARRIED: [u32; 4] = [0x4c49_4f43, 0x5a72_3152, 0, 0];

#[cfg(target_family = "wasm")]
fn carried(name: &str) -> Option<Vec<u8>> {
    // SAFETY: a static; the script changes it after the compiler saw it.
    let [_, _, at, len] = unsafe { std::ptr::read_volatile(&raw const CARRIED) };
    (len != 0).then_some(())?;
    // SAFETY: a data segment of the script's, which nothing else uses.
    let bytes = unsafe { std::slice::from_raw_parts(at as *const u8, len as usize) };
    find(std::io::Cursor::new(bytes), name)
}

/// The entry `name` of those `f` ends with.
fn find(mut f: impl std::io::Read + std::io::Seek, name: &str) -> Option<Vec<u8>> {
    use std::io::SeekFrom;
    let mut end = f.seek(SeekFrom::End(0)).ok()?;
    loop {
        let mut tail = [0u8; 16];
        f.seek(SeekFrom::Start(end.checked_sub(16)?)).ok()?;
        f.read_exact(&mut tail).ok()?;
        (tail[8..] == *CARRIED_MAGIC).then_some(())?;
        let len = u64::from_le_bytes(tail[..8].try_into().ok()?);
        let start = (end - 16).checked_sub(len)?;
        let mut entry = vec![0; name.len()];
        f.seek(SeekFrom::Start(start)).ok()?;
        f.read_exact(&mut entry).ok()?;
        if entry == name.as_bytes() {
            let mut bytes = vec![0; usize::try_from(len.checked_sub(name.len() as u64)?).ok()?];
            f.read_exact(&mut bytes).ok()?;
            return Some(bytes);
        }
        end = start;
    }
}

/// What [`start_reading`] reads, and the entry it is.
type Reading = (PathBuf, std::thread::JoinHandle<Option<Vec<NativeBody>>>);

static READING: Mutex<Option<Reading>> = Mutex::new(None);

/// Read the runtime most programs of this host take while the program's
/// front end runs: [`bodies`] waits for less.
pub fn start_reading(target: Target) {
    compiler::macros::set_rt_strategy(common::MemoryStrategy::Counting, &[], false);
    let Some(entry) = cache_file(target) else { return };
    let (path, name) = (entry.clone(), entry_name(target));
    if let Ok(thread) = std::thread::Builder::new().name("coil-runtime".into()).spawn(move || read(Some(&path), &name)) {
        *READING.lock().unwrap_or_else(|e| e.into_inner()) = Some((entry, thread));
    }
}

/// What [`start_reading`] read, when that was `entry`.
fn read_ahead(entry: Option<&Path>) -> Option<Vec<NativeBody>> {
    let mut reading = READING.lock().unwrap_or_else(|e| e.into_inner());
    if reading.as_ref().map(|(path, _)| path.as_path()) != entry {
        return None;
    }
    let (_, thread) = reading.take()?;
    drop(reading);
    thread.join().ok()?
}

/// What the WebAssembly engine's programs are compiled for.
const INSIDE: Target = Target { triple: "wasm32-wasip1", facts: Some("wasm32-wasip1") };

/// Compile the runtime of [`inside`] now in a wasm `coil` that carries none:
/// it cannot in the middle of a program's compile.
#[cfg(target_family = "wasm")]
pub fn prepare_inside() {
    compiler::macros::set_rt_strategy(common::MemoryStrategy::Counting, &[], false);
    if carried(&entry_name(INSIDE)).is_none() {
        eprintln!("note: this build of coil carries no runtime (scripts/embed_runtime.py): compiling it");
        let _ = inside();
    }
}

/// The runtime for code the compiler runs itself, in the WebAssembly engine:
/// once per process. Its labels are past any program's.
pub fn inside() -> Result<&'static [NativeBody], String> {
    static BODIES: OnceLock<Result<Vec<NativeBody>, String>> = OnceLock::new();
    let load = || bodies(INSIDE, 1 << 30, common::MemoryStrategy::Counting, &[], false);
    // On a thread of its own: this one is in the middle of a compile, whose
    // settings are the thread's. A wasm `coil` has one thread, and what it
    // carries takes no compile.
    let on_thread = || {
        if cfg!(target_family = "wasm") {
            return load();
        }
        match std::thread::Builder::new().name("coil-runtime".into()).stack_size(STACK).spawn(load) {
            Ok(thread) => thread.join().unwrap_or_else(|_| Err("the runtime written in Coil does not compile".to_string())),
            Err(e) => Err(format!("cannot start a thread: {e}")),
        }
    };
    BODIES.get_or_init(on_thread).as_deref().map_err(Clone::clone)
}

/// The stack of a thread that compiles.
const STACK: usize = 256 << 20;

/// Compile the runtime with an empty program, always optimized.
fn compile(target: Target) -> Result<Vec<NativeBody>, String> {
    native_mir::without_native_capture(|| {
        let mut pipeline = compiler::Pipeline::new();
        // Nothing of it is computed while compiling: what computes needs
        // the runtime first.
        pipeline.set_macro_host(None);
        let mut grants = compiler::HostGrants::deny_all();
        grants.target = target.facts.map(str::to_string);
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
    for part in [&FORMAT.to_le_bytes(), coil_build_id::BUILD_ID.as_bytes(), flags.as_bytes(), target.facts.unwrap_or_default().as_bytes(), target.triple.as_bytes()] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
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

    /// A `coil` gives out the runtime it carries by its name only.
    #[test]
    fn a_carried_runtime_is_found_by_name() {
        let part = |bytes: &[u8], magic: &[u8; 8]| [bytes, &(bytes.len() as u64).to_le_bytes(), magic].concat();
        let find = |bytes: &[u8], name: &str| find(std::io::Cursor::new(bytes), name);
        let plain = b"the compiler, itself".to_vec();
        let with = [plain.clone(), part(b"name5678more", CARRIED_MAGIC), part(b"name1234mir", CARRIED_MAGIC)].concat();
        assert_eq!(find(&with, "name1234").as_deref(), Some(&b"mir"[..]));
        assert_eq!(find(&with, "name5678").as_deref(), Some(&b"more"[..]));
        assert_eq!(find(&with, "name9999"), None);
        for none in [&plain, &with[with.len() - 20..].to_vec(), &Vec::new()] {
            assert_eq!(find(none, "name1234"), None);
        }
    }
}

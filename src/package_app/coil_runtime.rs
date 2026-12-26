//! The bodies of the runtime written in Coil, for `--runtime coil`
//! (docs/internals/coil-runtime-aot.md, "The runtime's own compile").
//!
//! They are the same for every program, and compiling them costs more than
//! most programs do. So the runtime compiles as a program of its own, and
//! its MIR is kept in `~/.cache/coil/runtime`. An entry's name is a sha256
//! of the compiler build, the runtime's source and the target, which is all
//! its MIR depends on: no flag of the program's reaches it. A strategy with
//! hooks of its own turns their calls on in the source
//! (`compiler::macros::set_rt_strategy`), so it has an entry of its own, and
//! so does a library.
use std::path::{Path, PathBuf};

use compiler::native_mir::{self, MirInst, NativeBody, archive};
use sha2::{Digest, Sha256};

use crate::build_cache::hex;
use crate::target::Target;

/// Bump when what a key covers changes.
const FORMAT: u64 = 1;

/// Entries kept, the newest: one per target built for, and a few builds.
const MAX_ENTRIES: usize = 16;

/// The runtime's bodies for `target`, with labels from `first_label` up, so
/// they join a program's under `memory`. They call its strategy's `hooks`.
/// A `library`'s host may map the heap's chunks.
pub(super) fn bodies(target: Target, first_label: u32, memory: common::MemoryStrategy, hooks: &[&str], library: bool) -> Result<Vec<NativeBody>, String> {
    compiler::macros::set_rt_strategy(memory, hooks, library);
    let cached = cache_file(target);
    let read = || cached.as_deref().and_then(|p| std::fs::read(p).ok()).and_then(|b| archive::decode(&b).ok());
    let mut bodies = match read() {
        Some((bodies, _)) => bodies,
        None => {
            // One process compiles it; the others that miss at the same
            // time wait for its entry instead of each compiling their own.
            let _lock = cached.as_deref().and_then(lock);
            match read() {
                Some((bodies, _)) => bodies,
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

/// Compile the runtime with an empty program, always optimized.
fn compile(target: Target) -> Result<Vec<NativeBody>, String> {
    native_mir::without_native_capture(|| {
        let mut pipeline = compiler::Pipeline::new();
        let mut grants = compiler::HostGrants::deny_all();
        grants.target = (!target.is_host()).then(|| target.triple.to_string());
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
    let mut h = Sha256::new();
    for part in [&FORMAT.to_le_bytes(), coil_build_id::BUILD_ID.as_bytes(), compiler::macros::rt_source().as_bytes(), target.triple.as_bytes()] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part);
    }
    Some(compiler::comptime_cache::user_cache_root()?.join("runtime").join(format!("{}.mir", hex(&h.finalize()))))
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

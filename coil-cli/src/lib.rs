//! Shared CLI helpers for coil binaries (archive load, runtime execute, git-style dispatch).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, exit};

use common::{
    ARCHIVE_VERSION, ArchiveDecodeError, ArchivedArchivedProgram, NativeLock, ProgramDebug,
    archive_version_compatible, decode_archived_program, default_natives_root,
    embedded_archive_slice, format_archive_version, read_embedded_native_lock,
    read_package_trailer, PackageTrailer,
};
use machine::DloadGate;

mod embed_api;

/// Errors loading a `.ccoil` / embedded archive blob.
#[derive(Debug)]
pub enum LoadErr {
    Missing,
    Corrupt,
    Version(u32),
    /// The archive's code was compiled for a memory strategy (its code)
    /// this runtime does not know.
    Memory(u8),
}

/// Owned archive payload restored by CLI and packaged execute.
pub struct LoadedArchive {
    pub startup: Vec<common::StartupOp>,
    pub main: Option<u32>,
    pub constants: Vec<u64>,
    pub strings: Vec<String>,
    pub static_slots: u32,
    pub debug: ProgramDebug,
    pub struct_layouts: Vec<common::CStructLayout>,
    /// Per-class field word kinds. Empty = every field unknown.
    pub class_word_kinds: Vec<common::ClassWordKinds>,
    pub static_word_kinds: Vec<u8>,
    /// The bodies' MIR.
    pub native_mir: Vec<u8>,
    /// The program's `extern fn`s.
    pub exports: Vec<common::ArchivedExport>,
    /// The memory strategy its code was compiled for.
    pub memory: common::MemoryStrategy,
    pub memory_options: common::MemoryOptions,
    /// The qualified strategy type selected at compile time.
    pub strategy_type: String,
}

/// Deserialize an `ArchivedProgram` blob (from `.ccoil` or an embedded slice).
pub fn load_archive_bytes(buffer: &[u8]) -> Result<LoadedArchive, LoadErr> {
    let align = std::mem::align_of::<ArchivedArchivedProgram>();
    if (buffer.as_ptr() as usize).is_multiple_of(align) {
        decode_archive(buffer)
    } else {
        let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(buffer.len());
        aligned.extend_from_slice(buffer);
        decode_archive(&aligned)
    }
}

fn decode_archive(buffer: &[u8]) -> Result<LoadedArchive, LoadErr> {
    let program = decode_archived_program(buffer).map_err(|e| match e {
        ArchiveDecodeError::Corrupt => LoadErr::Corrupt,
        ArchiveDecodeError::Version(v) => LoadErr::Version(v),
    })?;
    // Code compiled for a strategy this runtime does not know would run
    // under the wrong one: refused.
    let memory = common::MemoryStrategy::from_code(program.memory).ok_or(LoadErr::Memory(program.memory))?;
    let debug = program.debug_bundle();
    Ok(LoadedArchive {
        strategy_type: program.strategy_type,
        memory_options: program.memory_options,
        memory,
        constants: program.constants,
        strings: program.strings,
        static_slots: program.static_slot_count,
        debug,
        struct_layouts: program.struct_layouts,
        class_word_kinds: program.class_word_kinds,
        static_word_kinds: program.static_word_kinds,
        native_mir: program.native_mir,
        exports: program.exports,
        startup: program.startup,
        main: program.main,
    })
}

/// Load a `.ccoil` file from disk.
pub fn try_load_archive(path: &str) -> Result<LoadedArchive, LoadErr> {
    let mut f = std::fs::File::open(path).map_err(|_| LoadErr::Missing)?;
    let mut buffer = Vec::with_capacity(1024);
    f.read_to_end(&mut buffer).map_err(|_| LoadErr::Corrupt)?;
    load_archive_bytes(&buffer)
}

pub fn execute_archived_program(
    loaded: &LoadedArchive,
    entry: Option<&Path>,
    ffi_search_paths: Vec<PathBuf>,
    dload_gate: Option<DloadGate>,
    host_natives: Vec<std::sync::Arc<dyn machine::NativeFn>>,
    ffi: Option<machine::native::MachineHostFn>,
) -> bool {
    let (program, start) = program_start(loaded, entry, ffi_search_paths, dload_gate, host_natives, ffi);
    if let Some(panicked) = machine::run_natively(program, start) {
        return panicked;
    }
    eprintln!("coil: this archive's code does not cover the program");
    true
}

/// What the driver takes to run `loaded`: the program and how it starts.
fn program_start(
    loaded: &LoadedArchive,
    entry: Option<&Path>,
    ffi_search_paths: Vec<PathBuf>,
    dload_gate: Option<DloadGate>,
    host_natives: Vec<std::sync::Arc<dyn machine::NativeFn>>,
    ffi: Option<machine::native::MachineHostFn>,
) -> (std::sync::Arc<machine::ThreadProgram>, machine::NativeStart) {
    let base_dir = entry.and_then(|p| p.parent()).map(PathBuf::from);
    let program = std::sync::Arc::new(machine::ThreadProgram {
        startup: std::sync::Arc::new(loaded.startup.clone()),
        main: loaded.main,
        constants: std::sync::Arc::new(loaded.constants.clone()),
        strings: std::sync::Arc::new(loaded.strings.clone()),
        static_slot_count: loaded.static_slots,
        debug: loaded.debug.clone(),
        class_word_kinds: machine::class_kind_table(&loaded.class_word_kinds),
        static_word_kinds: std::sync::Arc::new(loaded.static_word_kinds.clone()),
        memory: loaded.memory,
        memory_options: loaded.memory_options,
    });
    let start = machine::NativeStart {
        base_dir,
        ffi_search_paths,
        dload_gate,
        struct_layouts: loaded.struct_layouts.iter().map(machine::CStructLayout::from_archive).collect(),
        shared_print: None,
        host_natives,
        ffi,
    };
    (program, start)
}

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

/// What an executable links for FFI: the runtime's hook and the start of
/// a package's FFI (its native lock: search paths and `dload` gate). An AOT
/// executable links it only when its program makes an FFI call
/// (`coil_aot_ffi`), so the others leave out libffi, `dload` and the gate.
pub struct FfiLink {
    pub hook: machine::native::MachineHostFn,
    /// The package's `dload` gate, with the natives-cache directories its
    /// lock names pushed to `search`; exits on a lock for another host.
    pub lock: fn(data: &[u8], trailer: PackageTrailer, search: &mut Vec<PathBuf>) -> Option<DloadGate>,
}

/// The full [`FfiLink`].
pub const FFI_LINK: FfiLink = FfiLink { hook: machine::FFI_HOOK, lock: native_lock_start };

/// The [`FfiLink`] of an AOT executable that links every library its
/// program loads and calls them all directly: no libffi, `dload` gate or
/// native lock at start (the libraries were checked when it linked).
pub const FFI_LINK_LINKED: FfiLink = FfiLink { hook: machine::FFI_LINKED_HOOK, lock: |_, _, _| None };

/// [`FfiLink::lock`].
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

/// Run the package linked into this executable on the host natives its
/// object links (`machine::native::aot_host_natives`) and the FFI it
/// links, if any: `Some(panicked)`, `None` when it cannot be read.
pub fn run_linked_package(package: &[u8], ffi: Option<&FfiLink>) -> Option<bool> {
    let exe = std::env::current_exe().ok()?;
    run_package(package, exe, machine::native::aot_host_natives(), ffi, |_, _| Ok(()))
}

/// A program on the runtime written in Coil that `coil package --no-aot`
/// appended to this executable.
#[cfg(not(target_family = "wasm"))]
pub struct EmbeddedImage {
    /// Its compiled code.
    pub code: Vec<u8>,
    /// The C libraries its native lock pins, from the natives cache, beside
    /// the executable or in its `lib/`.
    pub libraries: machine::OpenLibraries,
}

/// The compiled program appended to this executable (`is_code` tells one
/// from an archive). `Ok(None)`: there is none; `Err`: it cannot start.
#[cfg(not(target_family = "wasm"))]
pub fn embedded_image(is_code: impl FnOnce(&[u8]) -> bool) -> Result<Option<EmbeddedImage>, String> {
    let Some(exe) = std::env::current_exe().ok() else { return Ok(None) };
    let Some(data) = std::fs::read(&exe).ok() else { return Ok(None) };
    let Some(trailer) = read_package_trailer(&data) else { return Ok(None) };
    let Some(code) = embedded_archive_slice(&data, trailer).filter(|code| is_code(code)) else { return Ok(None) };
    check_package_version(trailer)?;
    let mut search = Vec::new();
    let gate = native_lock_start(&data, trailer, &mut search).unwrap_or_else(DloadGate::deny_all);
    search.extend(beside(&exe));
    Ok(Some(EmbeddedImage { code: code.to_vec(), libraries: machine::OpenLibraries::new(gate, None, search) }))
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

/// If this process is a packaged JIT runner, run the program appended to it,
/// `Some(panicked)`. It makes its native code at start:
/// `prepare` takes the archive's MIR and resolved policy and installs code for the
/// run. Its error stops the program.
pub fn try_run_embedded_with(prepare: impl FnOnce(&[u8], common::MemoryStrategy) -> Result<(), String>) -> Option<bool> {
    let exe = std::env::current_exe().ok()?;
    let data = std::fs::read(&exe).ok()?;
    run_package(&data, exe, machine::standard_host_natives(), Some(&FFI_LINK), prepare)
}

/// Run the package `data` held in this process's memory (it ends with its
/// trailer, as an appended one does): a runner on a host that cannot read
/// its own image (`coil-embed` for `wasm32-wasip1`). `exe` stands for the
/// running program (its directory is where FFI would look). `Some(panicked)`;
/// `None` when `data` holds no package.
pub fn run_package_in_memory(data: &[u8], exe: PathBuf, prepare: impl FnOnce(&[u8], common::MemoryStrategy) -> Result<(), String>) -> Option<bool> {
    run_package(data, exe, machine::standard_host_natives(), Some(&FFI_LINK), prepare)
}

/// Start the package in `data` for its host to call (the wasm runner of a
/// program with `extern fn`s, #3516): its startup and `main` run, and its
/// runtime stays for the calls. `Ok(None)`: `data` is not a package.
/// With `frames`, `main` runs as a task whose frames the host drives
/// ([`machine::Embedded::start_frames`], #3516).
pub fn start_package_in_memory(data: &[u8], exe: PathBuf, frames: bool, prepare: impl FnOnce(&[u8], common::MemoryStrategy) -> Result<(), String>) -> Result<Option<Box<machine::Embedded>>, String> {
    let Some((program, start)) = package_start(data, &exe, machine::standard_host_natives(), Some(&FFI_LINK), prepare)? else {
        return Ok(None);
    };
    let started = if frames { machine::Embedded::start_frames(program, start) } else { machine::Embedded::start(program, start) };
    started.map(Some).ok_or_else(|| "coil: this archive's code does not cover the program".to_string())
}

/// Run the package that ends `data`; `exe` is the running executable.
fn run_package(
    data: &[u8],
    exe: PathBuf,
    host_natives: Vec<std::sync::Arc<dyn machine::NativeFn>>,
    ffi: Option<&FfiLink>,
    prepare: impl FnOnce(&[u8], common::MemoryStrategy) -> Result<(), String>,
) -> Option<bool> {
    let (program, start) = match package_start(data, &exe, host_natives, ffi, prepare) {
        Ok(Some(ok)) => ok,
        Ok(None) => return None,
        Err(msg) => {
            eprintln!("{msg}");
            exit(1);
        }
    };
    if let Some(panicked) = machine::run_natively(program, start) {
        return Some(panicked);
    }
    eprintln!("coil: this archive's code does not cover the program");
    Some(true)
}

/// Start the package linked into this process for a host application to
/// call (`coil_runtime_new`, docs/internals/embedding.md): its startup runs,
/// and its `extern fn`s then run on the runtime returned.
pub fn start_linked_package(package: &[u8], ffi: Option<&FfiLink>) -> Result<Box<machine::Embedded>, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this executable: {e}"))?;
    let (program, start) = package_start(package, &exe, machine::native::aot_host_natives(), ffi, |_, _| Ok(()))?
        .ok_or_else(|| "the linked Coil package is corrupt".to_string())?;
    machine::Embedded::start(program, start).ok_or_else(|| "the linked native code does not cover the Coil program".to_string())
}

/// Start the `.ccoil` at `path` for a host application that loads it
/// (docs/internals/embedding.md, phase 4): `jit` makes its code. Its FFI
/// loads no library (a deny-all dload gate) for now.
pub fn start_loaded_archive(path: &Path, jit: impl FnOnce(&[u8], common::MemoryStrategy, &[common::ExportedFn], &ProgramDebug) -> Result<machine::embed::LoadedCode, String>) -> Result<Box<machine::Embedded>, String> {
    let shown = path.display();
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read `{shown}`: {e}"))?;
    let loaded = match load_archive_bytes(&bytes) {
        Ok(ok) => ok,
        Err(LoadErr::Version(v)) => {
            return Err(format!(
                "`{shown}` is archive version {}, which this runtime ({}) does not load: rebuild it",
                format_archive_version(v),
                format_archive_version(ARCHIVE_VERSION)
            ));
        }
        Err(_) => return Err(format!("`{shown}` is not a Coil archive, or is from an older coil: rebuild it")),
    };
    let mut exports = Vec::with_capacity(loaded.exports.len());
    for x in &loaded.exports {
        exports.push(x.exported().ok_or_else(|| format!("`{shown}`: `extern fn {}` has a signature this runtime cannot read", x.symbol))?);
    }
    let (code, entries) = jit(&loaded.native_mir, loaded.memory, &exports, &loaded.debug).map_err(|e| format!("`{shown}`: {e}"))?;
    let (program, start) = program_start(&loaded, Some(path), Vec::new(), Some(DloadGate::deny_all()), machine::standard_host_natives(), Some(FFI_LINK.hook));
    machine::Embedded::load(program, start, code, entries).ok_or_else(|| format!("`{shown}`: its native code does not cover the program"))
}

/// The program that ends `data` and how it starts; `Ok(None)` when `data`
/// holds no package, `Err` the message when it cannot start.
fn package_start(
    data: &[u8],
    exe: &Path,
    host_natives: Vec<std::sync::Arc<dyn machine::NativeFn>>,
    ffi: Option<&FfiLink>,
    prepare: impl FnOnce(&[u8], common::MemoryStrategy) -> Result<(), String>,
) -> Result<Option<(std::sync::Arc<machine::ThreadProgram>, machine::NativeStart)>, String> {
    let Some(trailer) = read_package_trailer(data) else { return Ok(None) };
    let Some(archive) = embedded_archive_slice(data, trailer) else { return Ok(None) };

    check_package_version(trailer)?;
    let loaded = match load_archive_bytes(archive) {
        Ok(ok) => ok,
        Err(LoadErr::Version(v)) => {
            return Err(format!(
                "embedded archive version {} is not compatible with runner {}",
                format_archive_version(v),
                format_archive_version(ARCHIVE_VERSION)
            ));
        }
        Err(_) => return Err("embedded archive is corrupt".to_string()),
    };

    let mut ffi_search_paths = Vec::new();
    let dload_gate = match ffi {
        Some(ffi) => (ffi.lock)(data, trailer, &mut ffi_search_paths),
        // `coil package` links FFI whenever the program makes an FFI call.
        None if trailer.uses_ffi() || trailer.has_native_lock() => {
            return Err("error: this executable was linked without FFI, but its package uses FFI".to_string());
        }
        None => None,
    };

    // Prefer cache dirs, then $ORIGIN and $ORIGIN/lib.
    ffi_search_paths.extend(beside(exe));

    prepare(&loaded.native_mir, loaded.memory).map_err(|msg| format!("error: {msg}"))?;
    Ok(Some(program_start(&loaded, Some(exe), ffi_search_paths, dload_gate, host_natives, ffi.map(|f| f.hook))))
}

/// Path of `name` beside `exe`, including the host suffix (`.exe` on Windows).
pub fn sibling_bin(exe: &Path, name: &str) -> PathBuf {
    exe.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// Resolve `coil-{name}` beside the current executable and re-exec with remaining args.
///
/// Argv for the helper is `env::args().skip(2)` (drops program name + subcommand).
pub fn dispatch_helper(sub: &str) -> ! {
    dispatch_helper_as(sub, sub, &[])
}

/// `coil {sub}` served by `coil-{helper}`: re-exec it with `leading` before
/// the forwarded args (`coil mutate …` → `coil-test mutate …`).
pub fn dispatch_helper_as(sub: &str, helper: &str, leading: &[&str]) -> ! {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("coil: cannot resolve current executable: {e}");
            exit(1);
        }
    };
    let helper_name = format!("coil-{helper}");
    let helper = sibling_bin(&exe, &helper_name);
    if !helper.is_file() {
        eprintln!(
            "`coil {sub}` requires `{helper_name}` next to this binary\n\
             (looked for {})",
            helper.display()
        );
        exit(1);
    }
    let args: Vec<String> = leading
        .iter()
        .map(|a| (*a).to_string())
        .chain(std::env::args().skip(2))
        .collect();
    let mut command = Command::new(&helper);
    command.args(&args);
    // The helper refuses to run when built from other sources (#1598).
    coil_build_id::mark_helper(&mut command, &exe);
    let status = command.status();
    match status {
        Ok(s) if s.code().is_none() => {
            // Killed by a signal (a crash in native code, or the OOM killer):
            // the helper printed nothing about it, so say so here.
            let what = signal_name(&s);
            eprintln!("coil: `{helper_name}` was terminated by {what}");
            if helper_name == "coil-test" && !single_job(&args) {
                eprintln!(
                    "  note: tests run on several workers at once; a native library that is not \
                     thread-safe can crash this way (try `-j 1`)"
                );
            }
            exit(1)
        }
        Ok(s) => exit(s.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("coil: failed to exec `{}`: {e}", helper.display());
            exit(1);
        }
    }
}

/// Where `coil wire` finds wire: beside this coil, then in
/// `$COIL_HOME/bin` (where `spool setup` installs it), then on `path`.
pub fn find_wire(exe: &Path, coil_home: Option<&Path>, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let name = format!("wire{}", std::env::consts::EXE_SUFFIX);
    let beside = sibling_bin(exe, "wire");
    if beside.is_file() {
        return Some(beside);
    }
    if let Some(home) = coil_home {
        let p = home.join("bin").join(&name);
        if p.is_file() {
            return Some(p);
        }
    }
    std::env::split_paths(path?).map(|dir| dir.join(&name)).find(|p| p.is_file())
}

/// `coil wire ARGS`: run wire (a separate program, ardax-corp/wire) with
/// ARGS and exit with its status. wire is not built from coil's sources,
/// so there is no build-id check.
pub fn dispatch_wire() -> ! {
    let exe = std::env::current_exe().unwrap_or_default();
    let home = std::env::var_os("COIL_HOME").map(PathBuf::from).or_else(|| {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
        Some(PathBuf::from(home).join(".coil"))
    });
    let path = std::env::var_os("PATH");
    let Some(wire) = find_wire(&exe, home.as_deref(), path.as_deref()) else {
        eprintln!(
            "`coil wire` runs wire, the build tool, which is not installed:\n\
             `spool setup` installs it into ~/.coil/bin (https://github.com/ardax-corp/wire)"
        );
        exit(1);
    };
    let status = Command::new(&wire).args(std::env::args().skip(2)).status();
    match status {
        Ok(s) => exit(s.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("coil: failed to run `{}`: {e}", wire.display());
            exit(1);
        }
    }
}

/// Whether `coil test` args already ask for one worker (`-j 1`, `-j1`,
/// `--jobs 1`, `--jobs=1`), so suggesting `-j 1` would not help.
fn single_job(args: &[String]) -> bool {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let value = match a.as_str() {
            "-j" | "--jobs" => it.next().map(String::as_str),
            _ => a.strip_prefix("--jobs=").or_else(|| a.strip_prefix("-j")),
        };
        if value.map(str::trim) == Some("1") {
            return true;
        }
    }
    false
}

/// `signal 11 (SIGSEGV)` for an exit status a signal ended.
fn signal_name(status: &std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            let name = match sig {
                4 => "SIGILL",
                6 => "SIGABRT",
                7 => "SIGBUS",
                8 => "SIGFPE",
                9 => "SIGKILL",
                11 => "SIGSEGV",
                15 => "SIGTERM",
                _ => return format!("signal {sig}"),
            };
            return format!("signal {sig} ({name})");
        }
    }
    let _ = status;
    "a signal".to_string()
}

/// Resolve the default package runner template (`coil-embed` beside this binary).
pub fn resolve_default_runner() -> Result<PathBuf, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("cannot resolve current executable: {e}"))?;
    let embed = sibling_bin(&exe, "coil-embed");
    if embed.is_file() {
        return Ok(embed);
    }
    Err(format!(
        "`coil-embed` not found next to {}; install it beside `coil` or pass `--runner PATH`",
        exe.display()
    ))
}

/// Marker `coil-embed` keeps in its image so `coil package` can tell a real
/// runner from any other binary. Stored reversed here so this crate's own
/// rodata never contains it: only `coil-embed` holds it forwards.
const RUNNER_MARKER_REVERSED: &[u8] = b"2v:rennur-debme-lioc";

/// Whether `bytes` is a `coil-embed` image (it carries [`RUNNER_MARKER_REVERSED`] forwards).
pub fn is_coil_embed_runner(bytes: &[u8]) -> bool {
    let marker: Vec<u8> = RUNNER_MARKER_REVERSED.iter().rev().copied().collect();
    bytes.windows(marker.len()).any(|w| w == marker.as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;
    

    #[test]
    fn sibling_bin_uses_host_exe_suffix() {
        let exe = Path::new("/opt/coil").join(format!("coil{}", std::env::consts::EXE_SUFFIX));
        let helper = sibling_bin(&exe, "coil-debug");
        let expected = format!("coil-debug{}", std::env::consts::EXE_SUFFIX);
        assert_eq!(
            helper.file_name().and_then(|n| n.to_str()),
            Some(expected.as_str())
        );
    }

    #[test]
    fn find_wire_looks_beside_coil_then_coil_home_then_path() {
        let base = std::env::temp_dir().join(format!("coil_find_wire_{}", std::process::id()));
        let name = format!("wire{}", std::env::consts::EXE_SUFFIX);
        let (bin, home, on_path) = (base.join("bin"), base.join("home"), base.join("path"));
        for d in [&bin, &home.join("bin"), &on_path] {
            std::fs::create_dir_all(d).unwrap();
        }
        let exe = bin.join(format!("coil{}", std::env::consts::EXE_SUFFIX));
        let path = std::env::join_paths([&on_path]).unwrap();
        assert_eq!(find_wire(&exe, Some(&home), Some(&path)), None);
        std::fs::write(on_path.join(&name), "").unwrap();
        assert_eq!(find_wire(&exe, Some(&home), Some(&path)), Some(on_path.join(&name)));
        std::fs::write(home.join("bin").join(&name), "").unwrap();
        assert_eq!(find_wire(&exe, Some(&home), Some(&path)), Some(home.join("bin").join(&name)));
        std::fs::write(bin.join(&name), "").unwrap();
        assert_eq!(find_wire(&exe, Some(&home), Some(&path)), Some(bin.join(&name)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn single_job_spots_every_spelling() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for one in [&["-j", "1"][..], &["-j1"], &["--jobs", "1"], &["--jobs=1"], &["tests", "-j", "1"]] {
            assert!(single_job(&args(one)), "{one:?}");
        }
        for many in [&[][..], &["-j", "4"], &["--jobs=12"], &["tests"]] {
            assert!(!single_job(&args(many)), "{many:?}");
        }
    }

}

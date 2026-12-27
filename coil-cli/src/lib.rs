//! Shared CLI helpers for coil binaries (archive load, runtime execute, git-style dispatch).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, exit};

use common::{ARCHIVE_VERSION, ArchiveDecodeError, ArchivedArchivedProgram, ProgramDebug, decode_archived_program, format_archive_version};
use machine::DloadGate;

#[cfg(not(target_family = "wasm"))]
mod embedded;
#[cfg(not(target_family = "wasm"))]
pub use embedded::{EmbeddedImage, embedded_image};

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
    /// The program compiled for a host to load ([`host_code`]).
    pub host_code: Vec<u8>,
    /// The C functions it declares: library, symbol.
    pub externs: Vec<(String, String)>,
    /// The hooks its strategy brings.
    pub strategy_hooks: Vec<String>,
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
        host_code: program.host_code,
        externs: program.externs,
        strategy_hooks: program.strategy_hooks,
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

/// The code in the `.ccoil` at `path` for a host application that loads it
/// (docs/internals/embedding.md, phase 4).
pub fn host_code(path: &Path) -> Result<Vec<u8>, String> {
    let shown = path.display();
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read `{shown}`: {e}"))?;
    match load_archive_bytes(&bytes) {
        Ok(loaded) if !loaded.host_code.is_empty() => Ok(loaded.host_code),
        Ok(loaded) if loaded.exports.is_empty() => Err(format!("`{shown}` has no `extern fn` for a host to call")),
        Ok(_) => Err(format!("`{shown}` has no code for a host to load: rebuild it with `coil compile`, which says why it cannot")),
        Err(LoadErr::Version(v)) => Err(format!(
            "`{shown}` is archive version {}, which this runtime ({}) does not load: rebuild it",
            format_archive_version(v),
            format_archive_version(ARCHIVE_VERSION)
        )),
        Err(_) => Err(format!("`{shown}` is not a Coil archive, or is from an older coil: rebuild it")),
    }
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

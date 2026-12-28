//! Shared clap flag groups for `coil` and the helper binaries it re-execs.
//!
//! Host grants, module roots, opt level, and log format are spelled once so
//! `coil compile` and `coil-test` / `coil-debug` / `coil-dissect` / `coil-lsp`
//! accept the same tokens. `coil-embed` does not depend on this crate.

pub mod completion;

use std::path::PathBuf;

use clap::{ArgMatches, Args, Command, FromArgMatches};
use compiler::{BuildProfile, ComptimeGrants, ComptimeLimits, ContractLevel, DebugLevel, HostGrants, OptLevel, Scoped};

/// SARIF / LSP diagnostic stream (commands that report through the compiler).
#[derive(Args, Clone, Debug, Default)]
pub struct LogFlags {
    /// Emit SARIF 2.1 diagnostics on stdout
    #[arg(long)]
    pub log_json: bool,
    /// Emit LSP Diagnostic NDJSON on stdout
    #[arg(long)]
    pub log_lsp: bool,
}

impl LogFlags {
    pub fn is_set(&self) -> bool {
        self.log_json || self.log_lsp
    }
}

/// The build profile (`--release`, `--profile`) and the knobs under it, for
/// commands that compile Coil source. `-O` / `--opt-level` is hidden: it
/// picks a raw optimization level for CI cells, the fuzzer and scripts.
#[derive(Args, Clone, Debug, Default)]
pub struct OptLevelFlags {
    /// Build for shipping: every optimization, only `requires` checked,
    /// function names and lines for backtraces (`--profile release`)
    #[arg(long, conflicts_with_all = ["profile", "opt_level"])]
    pub release: bool,
    /// Build profile: dev (default for running and compiling: every
    /// optimization, every contract checked, full debug info), release, or
    /// size (smaller code)
    #[arg(long, value_name = "NAME", value_parser = BuildProfile::parse, conflicts_with = "opt_level")]
    pub profile: Option<BuildProfile>,
    /// A raw optimization level instead of a profile, for testing the
    /// compiler: none/0, basic/1, standard/2, aggressive/3, size/s
    #[arg(short = 'O', long = "opt-level", value_name = "LEVEL", value_parser = parse_opt_level, hide = true)]
    pub opt_level: Option<OptLevel>,
    /// Contract checks: all, requires, off (default: all in the dev
    /// profile and in `coil test`, requires in release and size)
    #[arg(long, value_name = "LEVEL", value_parser = ContractLevel::parse)]
    pub contracts: Option<ContractLevel>,
    /// Compute pure calls with constant arguments at compile time: on
    /// (default) or off
    #[arg(long, value_name = "on|off", value_parser = parse_fold_calls, action = clap::ArgAction::Set)]
    pub fold_calls: Option<bool>,
    /// Free objects the compiler proves dead: on (default) or off
    #[arg(long, value_name = "on|off", value_parser = parse_early_free, action = clap::ArgAction::Set)]
    pub early_free: Option<bool>,
    /// Automatic fork-join of pure recursive calls and counted loops: on
    /// (default) or off
    #[arg(long, value_name = "on|off", value_parser = parse_auto_par, action = clap::ArgAction::Set)]
    pub auto_par: Option<bool>,
    /// Memory strategy the program is compiled for: rc (reference counts
    /// and the cycle collector, default), arena (an arena per heap; only
    /// resource objects are counted), gc (a tracing collector; only
    /// resource objects are counted) or none (nothing is
    /// counted or freed; experimental), or a registered name or qualified strategy type
    #[arg(long, value_name = "NAME")]
    pub memory: Option<String>,
    /// Treat warnings as errors, but for those in dependencies. `#[allow(CODE)]`
    /// on a block, function or class allows one
    #[arg(long)]
    pub deny_warnings: bool,
}

impl OptLevelFlags {
    /// Whether a profile or a level was given.
    pub fn is_set(&self) -> bool {
        self.opt_level.is_some() || self.release || self.profile.is_some()
    }

    /// The profile in force: the one given, else `default`. `None` when a
    /// raw `-O` level replaces profiles.
    pub fn profile_or(&self, default: BuildProfile) -> Option<BuildProfile> {
        if self.opt_level.is_some() {
            None
        } else if self.release {
            Some(BuildProfile::Release)
        } else {
            Some(self.profile.unwrap_or(default))
        }
    }

    /// The optimization level under the `dev` default.
    pub fn level(&self) -> OptLevel {
        self.level_or(BuildProfile::Dev)
    }

    pub fn level_or(&self, default: BuildProfile) -> OptLevel {
        match self.opt_level {
            Some(level) => level,
            None => self.profile_or(default).unwrap_or_default().opt_level(),
        }
    }

    /// `--contracts`, else the profile's. `None` under a raw `-O` level:
    /// the pipeline then follows the level.
    pub fn contracts_or(&self, default: BuildProfile) -> Option<ContractLevel> {
        self.contracts.or_else(|| self.profile_or(default).map(BuildProfile::contracts))
    }

    /// The profile's debug info when `-g` gives none. `dev` keeps the
    /// command's own default (`None`).
    pub fn debug_level_or(&self, asked: Option<DebugLevel>, default: BuildProfile) -> Option<DebugLevel> {
        asked.or_else(|| match self.profile_or(default) {
            Some(BuildProfile::Dev) | None => None,
            Some(p) => Some(p.debug_level()),
        })
    }
}

fn parse_opt_level(s: &str) -> Result<OptLevel, String> {
    OptLevel::parse(s).map_err(|_| {
        "invalid --opt-level (expected none|basic|standard|aggressive|size or 0|1|2|3|s)"
            .into()
    })
}

/// Flags for commands that run Coil code.
#[derive(Args, Clone, Debug, Default)]
pub struct RunFlags {
    /// At exit, print how many copy-on-write copies each source line made
    #[arg(long)]
    pub cow_report: bool,
    /// Run native code, or WebAssembly in `coil`'s own engine
    #[arg(long, value_name = "native|wasm", value_parser = RunEngine::parse)]
    pub engine: Option<RunEngine>,
}

/// What `coil FILE` and `coil run` run a program on (`--engine`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunEngine {
    Native,
    /// The module `coil package --target wasm32-wasip1` writes
    /// (`coil_host::engine`). All that `coil` built for wasm has.
    Wasm,
}

impl Default for RunEngine {
    fn default() -> Self {
        if cfg!(target_family = "wasm") { Self::Wasm } else { Self::Native }
    }
}

impl RunEngine {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "native" if cfg!(target_family = "wasm") => Err("this build of coil has no `--engine native`".to_string()),
            "native" => Ok(Self::Native),
            "wasm" => Ok(Self::Wasm),
            _ => Err(format!("invalid --engine `{text}` (expected native|wasm)")),
        }
    }
}

fn parse_early_free(s: &str) -> Result<bool, String> {
    match s {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(format!("invalid --early-free `{s}` (expected on|off)")),
    }
}

fn parse_fold_calls(s: &str) -> Result<bool, String> {
    match s {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(format!("invalid --fold-calls `{s}` (expected on|off)")),
    }
}

fn parse_auto_par(s: &str) -> Result<bool, String> {
    match s {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(format!("invalid --auto-par `{s}` (expected on|off)")),
    }
}

/// `-g0` / `-g1` / `-g2` for commands that compile Coil source
/// (coil-lang#1491). `--strip-debug` is `-g0`.
#[derive(Args, Clone, Debug, Default)]
pub struct DebugLevelFlags {
    /// Debug info: 0 none, 1 function names and lines, 2 lines and byte
    /// spans (default 2; 1 in the release and size profiles and for
    /// `coil package`)
    #[arg(short = 'g', value_name = "LEVEL", value_parser = DebugLevel::parse)]
    pub debug_level: Option<DebugLevel>,
    /// Omit all debug info (line table, function names, source paths): -g0
    #[arg(long, conflicts_with = "debug_level")]
    pub strip_debug: bool,
}

impl DebugLevelFlags {
    pub fn is_set(&self) -> bool {
        self.debug_level.is_some() || self.strip_debug
    }

    /// The level asked for, if any (`None`: the command's default).
    pub fn level(&self) -> Option<DebugLevel> {
        if self.strip_debug {
            Some(DebugLevel::None)
        } else {
            self.debug_level
        }
    }
}

/// Opt-stat dump (need a compile, not `run` / `test` / `debug`).
#[derive(Args, Clone, Debug, Default)]
pub struct CompileProfileFlags {
    /// Print IL optimization counters after compile (stderr)
    #[arg(long)]
    pub opt_stats: bool,
    /// Print the same counters as one JSON object (stderr)
    #[arg(long)]
    pub opt_stats_json: bool,
    /// Compile even when the build cache holds this program (see
    /// docs/internals/build-cache.md)
    #[arg(long)]
    pub no_build_cache: bool,
}

impl CompileProfileFlags {
    pub fn is_set(&self) -> bool {
        self.opt_stats || self.opt_stats_json
    }
}

/// Host capabilities and `dload` integrity. Default deny.
///
/// Capabilities are checked at **compile** (`E0406`–`E0411`, `E0414`).
/// `coil run out.ccoil` and coil-embed do not re-apply these flags; the artifact
/// is the grant. `--ffi-search-path` is lookup, not a dload grant.
/// `dload("c")` stays denied even with `--allow-dload c`; `extern "c"`
/// blocks need `--allow-libc`.
#[derive(Args, Clone, Debug, Default)]
pub struct HostGrantFlags {
    /// Allow env::exit
    #[arg(long)]
    pub allow_exit: bool,
    /// Allow running programs (the `process` module)
    #[arg(long)]
    pub allow_exec: bool,
    /// Allow FFI process-exec symbols (system, execve, …)
    #[arg(long)]
    pub allow_ffi_exec: bool,
    /// Allow `extern "c"` blocks and the system libraries the OS ships
    /// (`CoreServices`, `kernel32`, …), which reach past every other grant
    /// (not part of `--allow-all`)
    #[arg(long)]
    pub allow_libc: bool,
    /// Allow raw memory (`mem::raw`) in every module, or with `=MODULE` in
    /// that module and the modules under it (repeatable; not part of
    /// `--allow-all`)
    #[arg(long = "allow-memory", value_name = "MODULE", num_args = 0..=1, require_equals = true, default_missing_value = "", action = clap::ArgAction::Append)]
    pub allow_memory: Vec<String>,
    /// Allow opening files for reading and inspecting the file system
    #[arg(long)]
    pub allow_read: bool,
    /// Allow opening files for writing, creating, removing and renaming
    #[arg(long)]
    pub allow_write: bool,
    /// Allow connecting, listening on and binding sockets
    #[arg(long)]
    pub allow_net: bool,
    /// Allow reading and changing environment variables and the working directory
    #[arg(long)]
    pub allow_env: bool,
    /// Allow everything above (not dload)
    #[arg(short = 'A', long)]
    pub allow_all: bool,
    /// Allow dload of STEM (repeatable). Still needs --dload-pin or --dload-trusted.
    #[arg(long = "allow-dload", value_name = "STEM", action = clap::ArgAction::Append)]
    pub allow_dload: Vec<String>,
    /// Extra FFI library search directory (repeatable; lookup only)
    #[arg(long = "ffi-search-path", value_name = "DIR", action = clap::ArgAction::Append)]
    pub ffi_search_path: Vec<PathBuf>,
    /// The library dload loads for STEM must have this SHA-256 (repeatable)
    #[arg(
        long = "dload-pin",
        value_name = "STEM=SHA256",
        value_parser = parse_dload_pin,
        action = clap::ArgAction::Append
    )]
    pub dload_pin: Vec<(String, String)>,
    /// Load STEM's library without a hash check (repeatable)
    #[arg(long = "dload-trusted", value_name = "STEM", action = clap::ArgAction::Append)]
    pub dload_trusted: Vec<String>,
    /// Most per-type clones of generic code one compile makes (default
    /// 4096); past it a ground call takes the shared generic body (E0804)
    #[arg(long = "clone-budget", value_name = "N")]
    pub clone_budget: Option<usize>,
    /// Most steps (loop iterations + calls) one compile-time evaluation may
    /// run, such as a macro call (default 1000000000)
    #[arg(long = "comptime-steps", value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub comptime_steps: Option<u64>,
    /// Most memory, in MiB, one compile-time evaluation may keep live
    /// (default 1024)
    #[arg(long = "comptime-mem", value_name = "MIB", value_parser = clap::value_parser!(u64).range(1..=1 << 40))]
    pub comptime_mem: Option<u64>,
    /// Let compile-time code read files under PATH; `MODULE=PATH` for code in
    /// MODULE and the modules under it only (repeatable)
    #[arg(long = "comptime-read", value_name = "[MODULE=]PATH", action = clap::ArgAction::Append)]
    pub comptime_read: Vec<String>,
    /// Let compile-time code write files under PATH (repeatable, `MODULE=` as above)
    #[arg(long = "comptime-write", value_name = "[MODULE=]PATH", action = clap::ArgAction::Append)]
    pub comptime_write: Vec<String>,
    /// Let compile-time code read environment variable NAME (repeatable,
    /// `MODULE=` as above)
    #[arg(long = "comptime-env", value_name = "[MODULE=]NAME", action = clap::ArgAction::Append)]
    pub comptime_env: Vec<String>,
    /// Let compile-time code connect to HOST (any port) or HOST:PORT over
    /// TCP (repeatable, `MODULE=` as above)
    #[arg(long = "comptime-net", value_name = "[MODULE=]HOST[:PORT]", action = clap::ArgAction::Append)]
    pub comptime_net: Vec<String>,
    /// Most seconds one compile-time evaluation may take, checked at each
    /// IO call; one connect or read waits at most 30 (default 300)
    #[arg(long = "comptime-timeout", value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))]
    pub comptime_timeout: Option<u64>,
    /// Keep the results of compile-time IO in DIR (default
    /// ~/.cache/coil/comptime)
    #[arg(long = "comptime-cache", value_name = "DIR")]
    pub comptime_cache: Option<PathBuf>,
    /// Use cached compile-time results only: a result that is not cached
    /// may not read the environment or run a program
    #[arg(long = "comptime-offline", conflicts_with = "comptime_refresh")]
    pub comptime_offline: bool,
    /// Compute cached compile-time results that used the environment or a
    /// program again, and report which changed
    #[arg(long = "comptime-refresh")]
    pub comptime_refresh: bool,
    /// Define NAME for `comptime if` (repeatable): `target::defined("NAME")`
    /// is true and `target::value("NAME")` is VALUE (or "")
    #[arg(long = "define", value_name = "NAME[=VALUE]", action = clap::ArgAction::Append)]
    pub define: Vec<String>,
}

/// Parse grant and compile-time limit flags from `words` (a test file's
/// `// @flags` header), as the command line would.
pub fn parse_grant_flags(words: &[&str]) -> Result<HostGrantFlags, String> {
    #[derive(clap::Parser)]
    #[command(no_binary_name = true, disable_help_flag = true)]
    struct Words {
        #[command(flatten)]
        grants: HostGrantFlags,
    }
    <Words as clap::Parser>::try_parse_from(words)
        .map(|w| w.grants)
        .map_err(|e| e.render().to_string().lines().next().unwrap_or("bad flags").to_string())
}

/// `STEM=SHA256` with a 64-digit hex digest.
pub fn parse_dload_pin(s: &str) -> Result<(String, String), String> {
    let (stem, hash) = s
        .split_once('=')
        .ok_or_else(|| format!("expected STEM=SHA256, got `{s}`"))?;
    if stem.is_empty() {
        return Err(format!("missing stem in `{s}`"));
    }
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("`{hash}` is not a 64-digit hex SHA-256"));
    }
    Ok((stem.to_string(), hash.to_ascii_lowercase()))
}

impl HostGrantFlags {
    pub fn is_set(&self) -> bool {
        self.allow_exit
            || self.allow_exec
            || self.allow_ffi_exec
            || self.allow_libc
            || !self.allow_memory.is_empty()
            || self.allow_read
            || self.allow_write
            || self.allow_net
            || self.allow_env
            || self.allow_all
            || !self.allow_dload.is_empty()
            || !self.ffi_search_path.is_empty()
            || !self.dload_pin.is_empty()
            || !self.dload_trusted.is_empty()
            || self.clone_budget.is_some()
            || self.comptime_steps.is_some()
            || self.comptime_mem.is_some()
            || !self.comptime_read.is_empty()
            || !self.comptime_write.is_empty()
            || !self.comptime_env.is_empty()
            || !self.comptime_net.is_empty()
            || self.comptime_timeout.is_some()
            || self.comptime_cache.is_some()
            || self.comptime_offline
            || self.comptime_refresh
            || !self.define.is_empty()
    }

    /// The `--comptime-read` / `-write` / `-env` / `-net` grants.
    fn comptime_io(&self) -> ComptimeGrants {
        let paths = |list: &[String]| list.iter().map(|g| Scoped::parse(g, |p| PathBuf::from(p))).collect();
        let names = |list: &[String]| list.iter().map(|g| Scoped::parse(g, |n| n.to_string())).collect();
        ComptimeGrants {
            read: paths(&self.comptime_read),
            write: paths(&self.comptime_write),
            env: names(&self.comptime_env),
            net: names(&self.comptime_net),
        }
    }

    /// Add these flags to `grants`: capabilities and lists add up, and a
    /// limit given here replaces the one in `grants`.
    pub fn apply_to(self, grants: &mut HostGrants) {
        let limits = grants.comptime;
        let steps = self.comptime_steps;
        let mem = self.comptime_mem;
        let timeout = self.comptime_timeout;
        let extra = self.into_grants();
        if extra.clone_budget.is_some() {
            grants.clone_budget = extra.clone_budget;
        }
        grants.comptime_io.extend(extra.comptime_io);
        if extra.comptime_cache.dir.is_some() {
            grants.comptime_cache.dir = extra.comptime_cache.dir;
        }
        grants.comptime_cache.offline |= extra.comptime_cache.offline;
        grants.comptime_cache.refresh |= extra.comptime_cache.refresh;
        grants.allow_exec |= extra.allow_exec;
        grants.allow_exit |= extra.allow_exit;
        grants.allow_ffi_exec |= extra.allow_ffi_exec;
        grants.allow_libc |= extra.allow_libc;
        grants.allow_memory.extend(extra.allow_memory);
        grants.allow_read |= extra.allow_read;
        grants.allow_write |= extra.allow_write;
        grants.allow_net |= extra.allow_net;
        grants.allow_env |= extra.allow_env;
        for stem in extra.allow_dload {
            grants.grant_dload_allow(stem);
        }
        for path in extra.ffi_search_paths {
            grants.add_ffi_search_path(path);
        }
        grants.dload_pins.extend(extra.dload_pins);
        grants.dload_trusted.extend(extra.dload_trusted);
        grants.defines.extend(extra.defines);
        grants.comptime = ComptimeLimits {
            steps: steps.unwrap_or(limits.steps),
            heap_bytes: mem.map_or(limits.heap_bytes, |m| m << 20),
            timeout_secs: timeout.unwrap_or(limits.timeout_secs),
        };
    }

    pub fn into_grants(self) -> HostGrants {
        let comptime_io = self.comptime_io();
        let mut grants = HostGrants {
            comptime_io,
            allow_exec: self.allow_exec,
            allow_exit: self.allow_exit,
            allow_ffi_exec: self.allow_ffi_exec,
            allow_libc: self.allow_libc,
            allow_memory: self.allow_memory,
            allow_read: self.allow_read,
            allow_write: self.allow_write,
            allow_net: self.allow_net,
            allow_env: self.allow_env,
            allow_dload: self.allow_dload,
            ffi_search_paths: self.ffi_search_path,
            dload_pins: self.dload_pin,
            dload_trusted: self.dload_trusted,
            clone_budget: self.clone_budget,
            comptime: ComptimeLimits {
                steps: self.comptime_steps.unwrap_or(ComptimeLimits::DEFAULT_STEPS),
                heap_bytes: self.comptime_mem.unwrap_or(ComptimeLimits::DEFAULT_MEM_MIB) << 20,
                timeout_secs: self.comptime_timeout.unwrap_or(ComptimeLimits::DEFAULT_TIMEOUT_SECS),
            },
            comptime_cache: compiler::comptime_cache::CacheConfig {
                dir: self.comptime_cache,
                offline: self.comptime_offline,
                refresh: self.comptime_refresh,
                replay: false,
            },
            defines: self.define.iter().map(|d| compiler::target_gate::parse_define(d)).collect(),
            target: None,
        };
        if self.allow_all {
            grants.grant_all();
        }
        grants
    }
}

/// Extra `use`/`mod` search directories (`--root`, repeatable).
#[derive(Args, Clone, Debug, Default)]
pub struct RootFlags {
    /// Extra module search directory (repeatable). Default is `src` under cwd.
    #[arg(long = "root", value_name = "DIR", action = clap::ArgAction::Append)]
    pub root: Vec<PathBuf>,
    /// Module root of dependency package NAME (repeatable). With any
    /// `--package`, each package resolves `use` on its own: see `--dep`.
    #[arg(long = "package", value_name = "NAME=DIR", action = clap::ArgAction::Append)]
    pub package: Vec<String>,
    /// The project (or package FROM) imports package NAME, under PREFIX
    /// when given (`use PREFIX::module`). Repeatable.
    #[arg(long = "dep", value_name = "[FROM/]NAME[:PREFIX]", action = clap::ArgAction::Append)]
    pub dep: Vec<String>,
}

impl RootFlags {
    pub fn is_set(&self) -> bool {
        !self.root.is_empty() || !self.package.is_empty() || !self.dep.is_empty()
    }

    /// Hand `--package` / `--dep` to every pipeline of this process.
    pub fn install_packages(&self) -> Result<(), String> {
        if self.package.is_empty() && self.dep.is_empty() {
            return Ok(());
        }
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let packages = compiler::Packages::parse(&self.package, &self.dep, &cwd)?;
        compiler::install_cli_packages(packages);
        Ok(())
    }
}

/// `--entry` as an alternative to a positional `.coil` file.
#[derive(Args, Clone, Debug, Default)]
pub struct EntryFlag {
    /// Entry `.coil` (instead of the positional file)
    #[arg(long = "entry", value_name = "FILE")]
    pub entry: Option<String>,
}

impl EntryFlag {
    pub fn is_set(&self) -> bool {
        self.entry.is_some()
    }
}

/// Positional file and `--entry`, or an empty string when both are absent.
///
/// The same path passed both ways is one entry. Two different paths is an error.
pub fn merge_entry(positional: Option<String>, flag: Option<String>) -> Result<String, String> {
    let pos = positional.filter(|s| !s.is_empty());
    let flag = flag.filter(|s| !s.is_empty());
    match (pos, flag) {
        (Some(a), Some(b)) if a != b => {
            Err("pass the entry as a positional file or `--entry`, not both".into())
        }
        (Some(a), _) => Ok(a),
        (_, Some(b)) => Ok(b),
        (None, None) => Ok(String::new()),
    }
}

/// Split glued `-O2` / `-Og` into `-O` plus the level.
///
/// Dispatch forwards the original argv, so helpers see `-O2` even though
/// clap's `-O` takes a separate value. `--…` tokens are left alone.
pub fn expand_o_shorts(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        if a.starts_with("-O") && a.len() > 2 && !a.starts_with("--") {
            out.push("-O".into());
            out.push(a[2..].into());
        } else {
            out.push(a.clone());
        }
    }
    out
}

/// Parse `args` with `command`. `Ok(None)` means the user asked for help.
pub fn parse_with<T: FromArgMatches>(
    command: Command,
    args: &[String],
) -> Result<Option<T>, String> {
    let matches = match command.try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(error) if is_help(&error) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    from_matches(matches)
}

fn from_matches<T: FromArgMatches>(matches: ArgMatches) -> Result<Option<T>, String> {
    T::from_arg_matches(&matches)
        .map(Some)
        .map_err(|error| error.to_string())
}

fn is_help(error: &clap::Error) -> bool {
    error.kind() == clap::error::ErrorKind::DisplayHelp
        || error.kind() == clap::error::ErrorKind::DisplayVersion
}

/// Write clap's long help for `command` (stdout, exit is the caller's).
pub fn print_command_help(mut command: Command, bin_name: &str) {
    command.set_bin_name(bin_name);
    let _ = command.print_long_help();
    println!();
}

/// Print a parse failure. Clap errors already end in a newline and name the usage.
pub fn print_cli_error(msg: &str) {
    if msg.ends_with('\n') {
        eprint!("{msg}");
    } else {
        eprintln!("{msg}");
    }
}

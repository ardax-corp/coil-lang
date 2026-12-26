//! What `coil package --target TRIPLE` builds for: a target's object
//! format, link flags, runtime and linker.
//!
//! A build for the host (no `--target`, `--target host`, or the host's own
//! triple) links as `coil` always has, with `cc` and the runtime beside
//! `coil`. A build for another target links with lld, which `coil` runs
//! itself (no C compiler, SDK or sysroot), with that target's link kit:
//! the directory `targets/<triple>/` ([`kit_dirs`]) holding its runtime,
//! startup objects, C library or import libraries, and `kit.toml`, which
//! says how they link ([`Kit`]). The layout is in
//! `docs/internals/cross-targets.md`.

// wasm `coil` makes no native code: it links nothing, only lists targets.
#![cfg_attr(target_family = "wasm", allow(dead_code))]

use std::fmt;
use std::path::{Path, PathBuf};

/// An operating system `coil package` can build for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Macos,
    Windows,
    /// Android: Linux with bionic, apps load a shared library.
    Android,
    /// iOS: an app links a static library in Xcode.
    Ios,
    /// WASI (`wasm32-wasip1`): no native code, the MIR interpreter.
    Wasi,
    /// Emscripten (`wasm32-unknown-emscripten`): a WebAssembly module and
    /// the JavaScript that loads it, for a browser or Node.
    Emscripten,
}

/// A CPU architecture `coil package` can build for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
    Wasm32,
}

/// A C library / ABI flavour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Env {
    Gnu,
    Musl,
    Msvc,
    /// macOS and iOS devices: libSystem.
    Apple,
    /// The iOS simulator: libSystem, built for the simulator.
    AppleSim,
    /// Android's bionic.
    Bionic,
    /// WASI preview 1.
    Wasi,
    /// Emscripten's libc and JavaScript.
    Emscripten,
}

/// How lld links a target: its driver (`-flavor`) and mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LldFlavor {
    /// `ld.lld` (ELF).
    Elf,
    /// `ld.lld -m i386pep` (lld's MinGW mode, PE/COFF).
    Mingw,
    /// `ld64.lld` (Mach-O).
    Macho,
}

impl LldFlavor {
    /// How `kit.toml` spells it (`lld_flavor`).
    pub fn name(self) -> &'static str {
        match self {
            LldFlavor::Elf => "elf",
            LldFlavor::Mingw => "mingw",
            LldFlavor::Macho => "macho",
        }
    }

    fn parse(s: &str) -> Option<LldFlavor> {
        [LldFlavor::Elf, LldFlavor::Mingw, LldFlavor::Macho].into_iter().find(|f| f.name() == s)
    }
}

/// A target `coil package` builds for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// The Rust / LLVM triple (`x86_64-pc-windows-gnu`).
    pub triple: &'static str,
    pub os: Os,
    pub arch: Arch,
    pub env: Env,
    /// How lld links it from another host; `None`: it builds only on a host
    /// of its own (glibc Linux: the glibc to link against is the host's;
    /// MSVC: its libraries are Microsoft's to ship).
    pub cross: Option<LldFlavor>,
}

/// Every target `--target` takes.
pub const TARGETS: &[Target] = &[
    Target { triple: "x86_64-unknown-linux-gnu", os: Os::Linux, arch: Arch::X86_64, env: Env::Gnu, cross: None },
    Target { triple: "aarch64-unknown-linux-gnu", os: Os::Linux, arch: Arch::Aarch64, env: Env::Gnu, cross: None },
    Target { triple: "x86_64-unknown-linux-musl", os: Os::Linux, arch: Arch::X86_64, env: Env::Musl, cross: Some(LldFlavor::Elf) },
    Target { triple: "aarch64-unknown-linux-musl", os: Os::Linux, arch: Arch::Aarch64, env: Env::Musl, cross: Some(LldFlavor::Elf) },
    Target { triple: "x86_64-apple-darwin", os: Os::Macos, arch: Arch::X86_64, env: Env::Apple, cross: Some(LldFlavor::Macho) },
    Target { triple: "aarch64-apple-darwin", os: Os::Macos, arch: Arch::Aarch64, env: Env::Apple, cross: Some(LldFlavor::Macho) },
    Target { triple: "x86_64-pc-windows-gnu", os: Os::Windows, arch: Arch::X86_64, env: Env::Gnu, cross: Some(LldFlavor::Mingw) },
    Target { triple: "aarch64-linux-android", os: Os::Android, arch: Arch::Aarch64, env: Env::Bionic, cross: Some(LldFlavor::Elf) },
    Target { triple: "x86_64-linux-android", os: Os::Android, arch: Arch::X86_64, env: Env::Bionic, cross: Some(LldFlavor::Elf) },
    // iOS: no link here; `--emit lib`, which Xcode links into the app.
    Target { triple: "aarch64-apple-ios", os: Os::Ios, arch: Arch::Aarch64, env: Env::Apple, cross: None },
    Target { triple: "aarch64-apple-ios-sim", os: Os::Ios, arch: Arch::Aarch64, env: Env::AppleSim, cross: None },
    Target { triple: "x86_64-pc-windows-msvc", os: Os::Windows, arch: Arch::X86_64, env: Env::Msvc, cross: None },
    Target { triple: "wasm32-wasip1", os: Os::Wasi, arch: Arch::Wasm32, env: Env::Wasi, cross: None },
    // WASI with threads (wasi-threads): shared memory, `thread::spawn` on
    // the host's threads. Hosts without them take `wasm32-wasip1`.
    Target { triple: "wasm32-wasip1-threads", os: Os::Wasi, arch: Arch::Wasm32, env: Env::Wasi, cross: None },
    Target { triple: "wasm32-unknown-emscripten", os: Os::Emscripten, arch: Arch::Wasm32, env: Env::Emscripten, cross: None },
];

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

impl Default for Target {
    /// The host; a host `--target` does not list is taken as Linux x86-64
    /// gnu (only its file names come from it: a host build links with `cc`
    /// as before).
    fn default() -> Self {
        Target::host().unwrap_or(TARGETS[0])
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.triple)
    }
}

impl std::str::FromStr for Target {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Target::parse(s)
    }
}

impl Target {
    /// The target `coil` runs on, when it is one `--target` takes.
    pub fn host() -> Option<Target> {
        Self::find(HOST_TRIPLE)
    }

    /// The target named `triple`.
    pub fn find(triple: &str) -> Option<Target> {
        TARGETS.iter().copied().find(|t| t.triple == triple)
    }

    /// Parse a `--target` value: a triple of [`TARGETS`], or `host`.
    pub fn parse(spec: &str) -> Result<Target, String> {
        if spec == "host" {
            return Ok(Self::default());
        }
        Self::find(spec).ok_or_else(|| {
            let known: Vec<&str> = TARGETS.iter().map(|t| t.triple).collect();
            format!("unknown target `{spec}`; one of: {} (or `host`)", known.join(", "))
        })
    }

    /// Whether this is the target `coil` runs on: it links with the host's
    /// `cc` and the runtime beside `coil`.
    pub fn is_host(self) -> bool {
        self.triple == HOST_TRIPLE || (HOST_TRIPLE.is_empty() && self == Self::default())
    }

    /// The triple to hand the native backend: `None` for the host.
    pub fn backend_triple(self) -> Option<String> {
        (!self.is_host()).then(|| self.triple.to_string())
    }

    /// The OS name, as `std::env::consts::OS` spells it.
    pub fn os_name(self) -> &'static str {
        match self.os {
            Os::Linux => "linux",
            Os::Macos => "macos",
            Os::Windows => "windows",
            Os::Android => "android",
            Os::Ios => "ios",
            Os::Wasi => "wasi",
            Os::Emscripten => "emscripten",
        }
    }

    /// The architecture, as `std::env::consts::ARCH` spells it.
    pub fn arch_name(self) -> &'static str {
        match self.arch {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
            Arch::Wasm32 => "wasm32",
        }
    }

    /// Whether a program for it is a WebAssembly module, which runs MIR on
    /// the interpreter and code `coil_wasm` compiles, not native code.
    pub fn is_wasm(self) -> bool {
        self.arch == Arch::Wasm32
    }

    /// What an executable's file name ends with.
    pub fn exe_suffix(self) -> &'static str {
        match self.os {
            Os::Windows => ".exe",
            Os::Wasi | Os::Emscripten => ".wasm",
            _ => "",
        }
    }

    /// What `rustc` names `coil-rt`'s static library (`[lib] name = "coil"`)
    /// for this target: MSVC has its own; the GNU one, which releases build,
    /// is named as on Unix.
    pub fn runtime_lib(self) -> &'static str {
        if self.env == Env::Msvc { "coil.lib" } else { "libcoil.a" }
    }

    /// The JIT runner's file name (`--no-aot`).
    pub fn runner(self) -> String {
        format!("coil-embed{}", self.exe_suffix())
    }

    /// The file a shared library `stem` is on this target.
    pub fn shared_lib_filename(self, stem: &str) -> String {
        match self.os {
            Os::Windows => format!("{stem}.dll"),
            Os::Macos | Os::Ios => format!("lib{stem}.dylib"),
            Os::Linux | Os::Android => format!("lib{stem}.so"),
            Os::Wasi | Os::Emscripten => format!("{stem}.wasm"),
        }
    }

    /// Whether an AOT executable links a library an `extern` block names by
    /// name, for the OS loader to bind at start: ELF `DT_NEEDED` with a run
    /// path. On macOS (`@rpath`) and Windows (the import table) only the
    /// runtime written in Coil does: the Rust one opens it at start. A
    /// static musl executable loads no shared library at all.
    pub fn links_shared_libraries(self, coil_runtime: bool) -> bool {
        match self.os {
            Os::Linux => self.env != Env::Musl,
            Os::Android => true,
            Os::Macos | Os::Ios | Os::Windows => coil_runtime,
            _ => false,
        }
    }

    /// The system libraries the runtime needs on a host link (`cc`), and
    /// dropping what nothing the program runs references.
    pub fn cc_system_libs(self) -> &'static [&'static str] {
        match self.os {
            Os::Macos | Os::Ios => &["-Wl,-dead_strip", "-liconv", "-lSystem", "-lc", "-lm"],
            Os::Windows => &["-Wl,--gc-sections", "-lkernel32", "-lntdll", "-luserenv", "-lws2_32", "-ldbghelp", "-lbcrypt", "-lsynchronization"],
            // bionic has no libpthread, librt or libutil: libc holds them.
            Os::Android => &["-Wl,--gc-sections", "-Wl,-z,max-page-size=16384", "-llog", "-ldl", "-lm", "-lc"],
            _ => &["-Wl,--gc-sections", "-ldl", "-lgcc_s", "-lutil", "-lrt", "-lpthread", "-lm", "-lc"],
        }
    }

    /// Whether a host link first tries `-fuse-ld=lld`: a smaller executable
    /// on Linux, and on windows-gnu what drops unreached runtime code at all
    /// (GNU ld keeps every `.pdata` entry).
    pub fn cc_tries_lld(self) -> bool {
        matches!(self.os, Os::Linux | Os::Android | Os::Windows)
    }

    /// Where this target's kit is looked for ([`kit_dirs`]).
    pub fn kit_dirs(self) -> Vec<PathBuf> {
        kit_dirs(self.triple)
    }
}

/// Where the kit of `triple` is looked for, in order: `COIL_TARGETS_DIR`,
/// `targets/` beside `coil`, then `$COIL_HOME/targets` and
/// `~/.coil/targets` (where spool installs kits), each `/<triple>`.
pub fn kit_dirs(triple: &str) -> Vec<PathBuf> {
    target_roots().into_iter().map(|d| d.join(triple)).collect()
}

/// The first file `name` in a kit directory of `triple`.
pub fn find_kit_file(triple: &str, name: &str) -> Option<PathBuf> {
    kit_dirs(triple).into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// The directories that hold a kit per triple (and `lld/`), in the order
/// they are searched.
fn target_roots() -> Vec<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let mut dirs = Vec::new();
    if let Some(d) = var("COIL_TARGETS_DIR") {
        dirs.push(d);
    }
    if let Some(bin) = coil_exe().as_deref().and_then(Path::parent) {
        dirs.push(bin.join("targets"));
    }
    if let Some(home) = var("COIL_HOME") {
        dirs.push(home.join("targets"));
    }
    if let Some(home) = var("HOME").or_else(|| var("USERPROFILE")) {
        dirs.push(home.join(".coil").join("targets"));
    }
    let mut seen = Vec::new();
    dirs.retain(|d| {
        let new = !seen.contains(d);
        seen.push(d.clone());
        new
    });
    dirs
}

/// The running `coil`, links resolved.
fn coil_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(std::fs::canonicalize(&exe).unwrap_or(exe))
}

/// The version of the `kit.toml` format this `coil` reads.
pub const KIT_FORMAT: u32 = 1;

/// A target's link kit: `kit.toml` and the directory it is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kit {
    pub dir: PathBuf,
    pub triple: String,
    /// The build of `coil` the kit's runtime goes with
    /// (`coil_build_id::BUILD_ID`).
    pub build_id: String,
    /// How lld links it; `None` (`"none"`): nothing to link (wasm32-wasip1,
    /// whose kit holds only its runner).
    pub flavor: Option<LldFlavor>,
    /// Startup objects, before the program's objects.
    pub pre: Vec<String>,
    /// Libraries after the program and its static libraries: the runtime,
    /// the unwinder, the C library.
    pub libs: Vec<String>,
    /// Objects last of all (`crtend.o`, `crtn.o`).
    pub post: Vec<String>,
    /// Libraries by name (`-l NAME`, found in the kit's directory): import
    /// libraries on Windows, `System` (`libSystem.tbd`) on macOS.
    pub system: Vec<String>,
}

impl Kit {
    /// The kit of `target`: the first directory of [`kit_dirs`] with a
    /// `kit.toml`, checked against `target` and this `coil`'s build.
    pub fn find(target: Target) -> Result<Kit, String> {
        let dirs = target.kit_dirs();
        let Some(dir) = dirs.iter().find(|d| d.join("kit.toml").is_file()) else {
            let tried: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
            return Err(format!(
                "no link kit for `{}` (looked in {}); install it with `spool target add {}`, or unpack `coil-target-{}.tar.gz` from this coil's release into one of those",
                target.triple,
                tried.join(", "),
                target.triple,
                target.triple
            ));
        };
        Kit::load(dir, target)
    }

    /// The kit in `dir`, checked against `target` and this `coil`'s build.
    pub fn load(dir: &Path, target: Target) -> Result<Kit, String> {
        let path = dir.join("kit.toml");
        let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
        let kit = Kit::parse(dir, &text).map_err(|e| format!("`{}`: {e}", path.display()))?;
        if kit.triple != target.triple {
            return Err(format!("`{}` is a kit for `{}`, not `{}`", path.display(), kit.triple, target.triple));
        }
        if kit.flavor != target.cross {
            return Err(format!("`{}`: lld_flavor `{}` does not link `{}`", path.display(), kit.flavor.map_or("none", LldFlavor::name), target.triple));
        }
        if kit.build_id != coil_build_id::BUILD_ID {
            return Err(format!(
                "the kit in `{}` is for another coil (build {}, this coil is {}): its runtime would not match the code this coil makes; install the kit of this coil's release",
                dir.display(),
                kit.build_id,
                coil_build_id::BUILD_ID
            ));
        }
        for name in kit.pre.iter().chain(&kit.libs).chain(&kit.post) {
            if !dir.join(name).is_file() {
                return Err(format!("`{}` names `{name}`, which is not in the kit", path.display()));
            }
        }
        Ok(kit)
    }

    /// Parse `kit.toml` (the subset of TOML it uses: `key = "string"`,
    /// `key = 1` and arrays of strings, `#` comments).
    pub fn parse(dir: &Path, text: &str) -> Result<Kit, String> {
        let fields = parse_flat_toml(text)?;
        let get = |key: &str| fields.iter().find(|(k, _)| k == key).map(|(_, v)| v);
        let string = |key: &str| match get(key) {
            Some(TomlValue::Str(s)) => Ok(s.clone()),
            Some(_) => Err(format!("`{key}` is not a string")),
            None => Err(format!("missing `{key}`")),
        };
        let list = |key: &str| match get(key) {
            Some(TomlValue::List(l)) => Ok(l.clone()),
            Some(_) => Err(format!("`{key}` is not a list of strings")),
            None => Ok(Vec::new()),
        };
        match get("format") {
            Some(TomlValue::Int(n)) if *n == i64::from(KIT_FORMAT) => {}
            Some(TomlValue::Int(n)) => return Err(format!("kit format {n}; this coil reads format {KIT_FORMAT}")),
            _ => return Err("missing `format`".to_string()),
        }
        let flavor = string("lld_flavor")?;
        let flavor = match flavor.as_str() {
            "none" => None,
            name => Some(LldFlavor::parse(name).ok_or_else(|| format!("unknown lld_flavor `{name}` (elf, mingw, macho or none)"))?),
        };
        let names = [list("pre")?, list("libs")?, list("post")?];
        if let Some(bad) = names.iter().flatten().find(|n| n.is_empty() || Path::new(n.as_str()).is_absolute() || n.split(['/', '\\']).any(|p| p == "..")) {
            return Err(format!("`{bad}` is not a file in the kit"));
        }
        let [pre, libs, post] = names;
        Ok(Kit { dir: dir.to_path_buf(), triple: string("triple")?, build_id: string("coil_build_id")?, flavor, pre, libs, post, system: list("system")? })
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// The runtime library in the kit, if it lists one.
    pub fn runtime(&self, target: Target) -> Option<PathBuf> {
        self.libs.iter().find(|l| Path::new(l.as_str()).file_name().is_some_and(|f| f == target.runtime_lib())).map(|l| self.file(l))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TomlValue {
    Str(String),
    Int(i64),
    List(Vec<String>),
}

/// `key = value` lines of a TOML file without tables; arrays may span
/// lines.
fn parse_flat_toml(text: &str) -> Result<Vec<(String, TomlValue)>, String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    let mut line = 1;
    let skip_space = |chars: &mut std::iter::Peekable<std::str::Chars>, line: &mut usize, newlines: bool| {
        while let Some(&c) = chars.peek() {
            match c {
                '#' => {
                    while chars.peek().is_some_and(|&c| c != '\n') {
                        chars.next();
                    }
                }
                '\n' if newlines => {
                    *line += 1;
                    chars.next();
                }
                ' ' | '\t' | '\r' => {
                    chars.next();
                }
                _ => break,
            }
        }
    };
    let string = |chars: &mut std::iter::Peekable<std::str::Chars>, line: usize| -> Result<String, String> {
        let mut s = String::new();
        loop {
            match chars.next() {
                Some('"') => return Ok(s),
                Some('\\') => match chars.next() {
                    Some('"') => s.push('"'),
                    Some('\\') => s.push('\\'),
                    Some('n') => s.push('\n'),
                    Some('t') => s.push('\t'),
                    other => return Err(format!("line {line}: unknown escape `\\{}`", other.unwrap_or(' '))),
                },
                Some('\n') | None => return Err(format!("line {line}: unterminated string")),
                Some(c) => s.push(c),
            }
        }
    };
    loop {
        skip_space(&mut chars, &mut line, true);
        let Some(&c) = chars.peek() else { break };
        if !(c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            return Err(format!("line {line}: expected `key = value`"));
        }
        let mut key = String::new();
        while chars.peek().is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-') {
            key.push(chars.next().expect("peeked"));
        }
        skip_space(&mut chars, &mut line, false);
        if chars.next() != Some('=') {
            return Err(format!("line {line}: expected `=` after `{key}`"));
        }
        skip_space(&mut chars, &mut line, false);
        let value = match chars.next() {
            Some('"') => TomlValue::Str(string(&mut chars, line)?),
            Some('[') => {
                let mut items = Vec::new();
                loop {
                    skip_space(&mut chars, &mut line, true);
                    match chars.next() {
                        Some(']') => break,
                        Some('"') => items.push(string(&mut chars, line)?),
                        _ => return Err(format!("line {line}: `{key}`: expected a string or `]`")),
                    }
                    skip_space(&mut chars, &mut line, true);
                    match chars.peek() {
                        Some(',') => {
                            chars.next();
                        }
                        Some(']') => {}
                        _ => return Err(format!("line {line}: `{key}`: expected `,` or `]`")),
                    }
                }
                TomlValue::List(items)
            }
            Some(c) if c.is_ascii_digit() => {
                let mut n = c.to_string();
                while chars.peek().is_some_and(|c| c.is_ascii_digit() || *c == '_') {
                    n.push(chars.next().expect("peeked"));
                }
                TomlValue::Int(n.replace('_', "").parse().map_err(|_| format!("line {line}: `{key}`: bad number"))?)
            }
            _ => return Err(format!("line {line}: `{key}`: expected a string, number or list")),
        };
        skip_space(&mut chars, &mut line, false);
        match chars.next() {
            None | Some('\n') => line += 1,
            Some(_) => return Err(format!("line {line}: more after the value of `{key}`")),
        }
        if out.iter().any(|(k, _)| *k == key) {
            return Err(format!("`{key}` is given twice"));
        }
        out.push((key, value));
    }
    Ok(out)
}

/// The lld `coil` runs for a cross link: `COIL_LLD`, else `lld/ld.lld` or
/// `lld/lld` in a [`target_roots`] directory, else `ld.lld`, `lld` or
/// `ld64.lld` on `PATH`. `coil` always passes `-flavor`, so any of lld's
/// names works.
pub fn find_lld() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("COIL_LLD").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let exe = std::env::consts::EXE_SUFFIX;
    let names = [format!("ld.lld{exe}"), format!("lld{exe}"), format!("ld64.lld{exe}")];
    for root in target_roots() {
        for name in &names {
            let p = root.join("lld").join(name);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in &names {
                let p = dir.join(name);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }
    Err("no lld to link with: install a coil release's `targets/lld` (or `spool target add`), lld from your distribution, or set COIL_LLD".to_string())
}

/// What lld writes: an executable, or a shared library (ELF only).
#[derive(Debug, Clone, Copy)]
pub enum LldOutput<'a> {
    Exe,
    /// A shared library named `soname` that exports what `version_script`
    /// lists (`--emit shared`).
    Shared { soname: &'a str, version_script: &'a Path },
}

/// The lld arguments that link `objects` (the program's object and the
/// static libraries `--link-static` names) into `exe` for `target` with
/// `kit`, stripping `strip` (`debug` only debug info, `all` the symbol
/// table too), then `extra` (`--link-arg`). The caller runs lld.
pub fn lld_args(target: Target, kit: &Kit, objects: &[PathBuf], exe: &Path, output: LldOutput, strip: Option<bool>, extra: &[String]) -> Vec<String> {
    let s = |p: &Path| p.display().to_string();
    let mut args: Vec<String> = Vec::new();
    let flavor = kit.flavor.unwrap_or(LldFlavor::Elf);
    match flavor {
        LldFlavor::Elf => {
            args.extend(["-flavor", "gnu"].map(String::from));
            match output {
                LldOutput::Exe => args.push("-static".to_string()),
                LldOutput::Shared { soname, version_script } => {
                    args.extend(["-shared".to_string(), "-soname".to_string(), soname.to_string(), format!("--version-script={}", s(version_script))]);
                }
            }
            args.extend(["--gc-sections", "--eh-frame-hdr", "-z", "noexecstack", "--build-id"].map(String::from));
            // Google Play takes 64-bit apps whose segments are 16 KB
            // aligned (devices with 16 KB pages).
            if target.os == Os::Android {
                args.extend(["-z", "max-page-size=16384"].map(String::from));
            }
        }
        LldFlavor::Mingw => {
            // lld's MinGW driver: console subsystem, `mainCRTStartup` (crt2.o).
            args.extend(["-flavor", "gnu", "-m", "i386pep", "--subsystem", "console", "--gc-sections", "-Bstatic"].map(String::from));
        }
        LldFlavor::Macho => {
            let (arch, min) = match target.arch {
                Arch::Aarch64 => ("arm64", "11.0"),
                _ => ("x86_64", "10.12"),
            };
            args.extend(["-flavor", "darwin", "-arch", arch, "-platform_version", "macos", min, min, "-dead_strip", "-adhoc_codesign"].map(String::from));
        }
    }
    args.push("-o".to_string());
    args.push(s(exe));
    args.push(format!("-L{}", kit.dir.display()));
    args.extend(kit.pre.iter().map(|f| s(&kit.file(f))));
    args.extend(objects.iter().map(|p| s(p)));
    let group = flavor != LldFlavor::Macho;
    if group {
        args.push("--start-group".to_string());
    }
    args.extend(kit.libs.iter().map(|f| s(&kit.file(f))));
    args.extend(kit.system.iter().map(|l| format!("-l{l}")));
    if group {
        args.push("--end-group".to_string());
    }
    args.extend(kit.post.iter().map(|f| s(&kit.file(f))));
    match (flavor, strip) {
        (_, None) => {}
        (LldFlavor::Macho, Some(_)) => args.push("-S".to_string()),
        (_, Some(false)) => args.push("--strip-debug".to_string()),
        (_, Some(true)) => args.push("--strip-all".to_string()),
    }
    if flavor == LldFlavor::Macho && strip == Some(true) {
        args.push("-x".to_string());
    }
    args.extend(extra.iter().cloned());
    args
}

/// One row of `coil targets`: whether `target` builds here, and from what.
struct TargetState {
    triple: &'static str,
    /// The kit's directory (`""`: none, or the host's own files).
    dir: String,
    ok: bool,
    /// Why it does not build here (`""` when it does), or how it does
    /// where that needs no kit.
    reason: String,
}

fn target_state(target: Target) -> TargetState {
    let state = |dir: String, ok: bool, reason: &str| TargetState { triple: target.triple, dir, ok, reason: reason.to_string() };
    if target.is_host() {
        return state(String::new(), true, "");
    }
    if target.os == Os::Ios {
        return state(String::new(), true, "`--emit lib`: Xcode links the app");
    }
    if target.cross.is_none() && !target.is_wasm() {
        return state(String::new(), false, "builds only on its own host");
    }
    let dirs = target.kit_dirs();
    let Some(dir) = dirs.iter().find(|d| d.join("kit.toml").is_file()) else {
        // A wasm kit is its runner; `kit.toml` is optional there.
        if target.is_wasm()
            && let Some(runner) = find_kit_file(target.triple, &target.runner())
        {
            return state(runner.parent().map(|d| d.display().to_string()).unwrap_or_default(), true, "");
        }
        return state(String::new(), false, "no kit installed");
    };
    match Kit::load(dir, target) {
        Ok(_) => state(dir.display().to_string(), true, ""),
        Err(e) => state(dir.display().to_string(), false, &e),
    }
}

/// A JSON string literal of `s`.
fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `coil targets`: every target, whether it builds here and from which
/// kit, and the lld cross links run. `--json` for tools (spool);
/// `--build-id` prints what a kit's `coil_build_id` must be.
pub fn cmd_targets(json: bool, build_id: bool) -> i32 {
    if build_id {
        println!("{}", coil_build_id::BUILD_ID);
        return 0;
    }
    let lld = find_lld();
    let rows: Vec<TargetState> = TARGETS.iter().map(|t| target_state(*t)).collect();
    if json {
        let targets: Vec<String> = rows
            .iter()
            .map(|r| format!("{{\"triple\":{},\"dir\":{},\"ok\":{},\"reason\":{}}}", json_str(r.triple), json_str(&r.dir), r.ok, json_str(&r.reason)))
            .collect();
        println!(
            "{{\"build_id\":{},\"host\":{},\"lld\":{},\"targets\":[{}]}}",
            json_str(coil_build_id::BUILD_ID),
            json_str(HOST_TRIPLE),
            json_str(&lld.as_ref().map(|p| p.display().to_string()).unwrap_or_default()),
            targets.join(",")
        );
        return 0;
    }
    println!("coil build {}", coil_build_id::BUILD_ID);
    match &lld {
        Ok(p) => println!("lld: {}", p.display()),
        Err(_) => println!("lld: none found (COIL_LLD, targets/lld/ beside coil, ~/.coil/targets/lld or PATH); needed for other targets"),
    }
    let width = TARGETS.iter().map(|t| t.triple.len()).max().unwrap_or(0);
    for r in &rows {
        let what = if r.triple == HOST_TRIPLE {
            "host (links with cc)".to_string()
        } else if r.ok && !r.dir.is_empty() {
            format!("kit {}", r.dir)
        } else if r.dir.is_empty() {
            r.reason.clone()
        } else {
            format!("kit {}: {}", r.dir, r.reason)
        };
        println!("  {:width$}  {what}", r.triple);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host link on windows-gnu names what the link kits import: a static
    /// native built with Rust's `ring` (coil-tls's libtls.a) calls
    /// `BCryptGenRandom`, and its standard library's locks `WaitOnAddress`.
    /// Its `.a` carries neither import library, and only the ordinary
    /// runtime brings the second along.
    #[test]
    fn windows_host_link_names_what_a_rust_static_imports() {
        let win = Target::parse("x86_64-pc-windows-gnu").unwrap();
        assert!(win.cc_system_libs().contains(&"-lbcrypt"));
        assert!(win.cc_system_libs().contains(&"-lsynchronization"));
    }

    #[test]
    fn every_target_parses_and_host_is_known() {
        for t in TARGETS {
            assert_eq!(Target::parse(t.triple).unwrap(), *t);
        }
        assert!(Target::parse("sparc-sun-solaris").unwrap_err().contains("unknown target"));
        let host = Target::parse("host").unwrap();
        assert!(host.is_host());
        assert_eq!(host.backend_triple(), None);
        if let Some(h) = Target::host() {
            assert_eq!(h, host);
        }
    }

    #[test]
    fn file_names_follow_the_target() {
        let win = Target::find("x86_64-pc-windows-gnu").unwrap();
        let mac = Target::find("aarch64-apple-darwin").unwrap();
        let musl = Target::find("x86_64-unknown-linux-musl").unwrap();
        assert_eq!(win.exe_suffix(), ".exe");
        assert_eq!(win.runner(), "coil-embed.exe");
        assert_eq!(win.shared_lib_filename("tls"), "tls.dll");
        assert_eq!(mac.shared_lib_filename("tls"), "libtls.dylib");
        assert_eq!(musl.shared_lib_filename("tls"), "libtls.so");
        assert!(!musl.links_shared_libraries(true));
        assert_eq!(Target::find("x86_64-pc-windows-msvc").unwrap().runtime_lib(), "coil.lib");
        assert_eq!(Target::find("x86_64-pc-windows-msvc").unwrap().cross, None);
        assert_eq!(Target::find("x86_64-unknown-linux-gnu").unwrap().cross, None);
    }

    fn kit_text(triple: &str, flavor: &str, build: &str) -> String {
        format!(
            "# a kit\nformat = 1\ntriple = \"{triple}\"\ncoil_build_id = \"{build}\"\nlld_flavor = \"{flavor}\"\n\
             pre = [\"crt1.o\", \"crti.o\"]\nlibs = [\n  \"libcoil.a\", # the runtime\n  \"libc.a\",\n]\npost = [\"crtn.o\"]\nsystem = []\n"
        )
    }

    #[test]
    fn kit_toml_parses_and_is_checked() {
        let kit = Kit::parse(Path::new("/k"), &kit_text("x86_64-unknown-linux-musl", "elf", "b1")).unwrap();
        assert_eq!(kit.flavor, Some(LldFlavor::Elf));
        let wasm = Kit::parse(Path::new("/k"), "format = 1\ntriple = \"wasm32-wasip1\"\ncoil_build_id = \"b\"\nlld_flavor = \"none\"\n").unwrap();
        assert_eq!(wasm.flavor, None);
        assert_eq!(kit.pre, ["crt1.o", "crti.o"]);
        assert_eq!(kit.libs, ["libcoil.a", "libc.a"]);
        assert_eq!(kit.post, ["crtn.o"]);
        assert!(kit.system.is_empty());
        let musl = Target::find("x86_64-unknown-linux-musl").unwrap();
        assert_eq!(kit.runtime(musl), Some(PathBuf::from("/k/libcoil.a")));

        assert!(Kit::parse(Path::new("/k"), &kit_text("t", "coff", "b")).unwrap_err().contains("lld_flavor"));
        assert!(Kit::parse(Path::new("/k"), "format = 2\n").unwrap_err().contains("format 2"));
        assert!(Kit::parse(Path::new("/k"), &kit_text("t", "elf", "b").replace("crt1.o", "../crt1.o")).is_err());
        assert!(Kit::parse(Path::new("/k"), "format = 1\nformat = 1\n").unwrap_err().contains("twice"));
        assert!(Kit::parse(Path::new("/k"), "format = 1 x\n").is_err());
    }

    #[test]
    fn a_kit_from_another_build_or_target_is_refused() {
        let dir = std::env::temp_dir().join(format!("coil-kit-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["crt1.o", "crti.o", "crtn.o", "libcoil.a", "libc.a"] {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        let musl = Target::find("x86_64-unknown-linux-musl").unwrap();
        let arm = Target::find("aarch64-unknown-linux-musl").unwrap();
        let write = |text: String| std::fs::write(dir.join("kit.toml"), text).unwrap();
        write(kit_text(musl.triple, "elf", coil_build_id::BUILD_ID));
        assert!(Kit::load(&dir, musl).is_ok());
        assert!(Kit::load(&dir, arm).unwrap_err().contains("is a kit for"));
        write(kit_text(musl.triple, "elf", "0.0.0-other"));
        assert!(Kit::load(&dir, musl).unwrap_err().contains("another coil"));
        write(kit_text(musl.triple, "elf", coil_build_id::BUILD_ID));
        std::fs::remove_file(dir.join("crtn.o")).unwrap();
        assert!(Kit::load(&dir, musl).unwrap_err().contains("crtn.o"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lld_args_put_the_kit_around_the_program() {
        let musl = Target::find("x86_64-unknown-linux-musl").unwrap();
        let kit = Kit::parse(Path::new("/k"), &kit_text(musl.triple, "elf", "b")).unwrap();
        let args = lld_args(musl, &kit, &[PathBuf::from("/t/program.o")], Path::new("/t/app"), LldOutput::Exe, Some(false), &[]);
        // Windows joins a kit file with `\`.
        let at = |a: &str| args.iter().position(|x| x.replace('\\', "/") == a).unwrap_or_else(|| panic!("{a} not in {args:?}"));
        assert!(at("-flavor") < at("-static"));
        assert!(at("/k/crti.o") < at("/t/program.o"));
        assert!(at("/t/program.o") < at("--start-group"));
        assert!(at("--start-group") < at("/k/libcoil.a") && at("/k/libc.a") < at("--end-group"));
        assert!(at("--end-group") < at("/k/crtn.o"));
        assert!(args.contains(&"--strip-debug".to_string()));

        let win = Target::find("x86_64-pc-windows-gnu").unwrap();
        let mut kit = Kit::parse(Path::new("/k"), &kit_text(win.triple, "mingw", "b")).unwrap();
        kit.system = vec!["kernel32".into()];
        let args = lld_args(win, &kit, &[], Path::new("/t/app.exe"), LldOutput::Exe, None, &["--foo".into()]);
        assert!(args.windows(2).any(|w| w == ["-m", "i386pep"]));
        assert!(args.contains(&"-lkernel32".to_string()));
        assert_eq!(args.last().map(String::as_str), Some("--foo"));

        let mac = Target::find("aarch64-apple-darwin").unwrap();
        let kit = Kit::parse(Path::new("/k"), &kit_text(mac.triple, "macho", "b")).unwrap();
        let args = lld_args(mac, &kit, &[], Path::new("/t/app"), LldOutput::Exe, Some(true), &[]);
        assert!(args.windows(2).any(|w| w == ["-flavor", "darwin"]));
        assert!(args.windows(2).any(|w| w == ["-arch", "arm64"]));
        assert!(!args.contains(&"--start-group".to_string()));
        assert!(args.contains(&"-x".to_string()));
    }

    /// An Android library is a shared object with 16 KB aligned segments,
    /// exporting what the version script lists.
    #[test]
    fn lld_args_link_a_shared_library_for_android() {
        let android = Target::find("aarch64-linux-android").unwrap();
        let mut kit = Kit::parse(Path::new("/k"), &kit_text(android.triple, "elf", "b")).unwrap();
        (kit.pre, kit.libs, kit.post, kit.system) = (Vec::new(), Vec::new(), Vec::new(), vec!["c".into(), "m".into(), "dl".into()]);
        let script = Path::new("/t/exports.map");
        let args = lld_args(android, &kit, &[PathBuf::from("/t/program.o")], Path::new("/t/libapp.so"), LldOutput::Shared { soname: "libapp.so", version_script: script }, None, &[]);
        assert!(!args.contains(&"-static".to_string()), "{args:?}");
        assert!(args.windows(3).any(|w| w == ["-shared", "-soname", "libapp.so"]), "{args:?}");
        assert!(args.iter().any(|a| a.starts_with("--version-script=") && a.ends_with("exports.map")), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["-z", "max-page-size=16384"]), "{args:?}");
        assert!(args.contains(&"-lc".to_string()));
        assert_eq!(android.os_name(), "android");
        assert_eq!(android.shared_lib_filename("app"), "libapp.so");
    }

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(json_str("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
    }

    #[test]
    fn kit_dirs_end_in_the_triple() {
        for d in kit_dirs("aarch64-apple-darwin") {
            assert!(d.ends_with("aarch64-apple-darwin"), "{}", d.display());
        }
    }
}

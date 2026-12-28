//! `coil package --target wasm32-wasip1` (or `wasm32-wasip1-threads`,
//! `wasm32-unknown-emscripten`): the parts of a package that are not
//! compiled code. The module itself is `coil_wasm::coil_rt`'s; here are the
//! C it links with, and for Emscripten the script that loads it and the
//! page (docs/internals/wasm.md, "Packaged programs").

use std::path::{Path, PathBuf};

/// The WASI target's triple.
pub const TRIPLE: &str = "wasm32-wasip1";

/// The Emscripten target's triple: a module and the JavaScript that loads
/// it.
pub const EMSCRIPTEN: &str = "wasm32-unknown-emscripten";

/// WASI with threads (wasi-threads, #3519): the module imports a shared
/// memory and `wasi.thread-spawn`, and each thread is an instance of the
/// module on that memory.
pub const THREADS: &str = "wasm32-wasip1-threads";

/// Where `coil` looks for a target's kit ([`crate::target::kit_dirs`]).
fn kit_dirs(triple: &str) -> Vec<PathBuf> {
    crate::target::kit_dirs(triple)
}

/// What a program's C libraries are linked with, from the WASI kit: its C
/// library and the compiler's builtins.
const C_LIBRARY: &str = "libc.a";
const BUILTINS: &str = "libcompiler_builtins.a";

/// The stack of the C a program links, the runtime's own.
const C_STACK: u32 = 1 << 20;

/// `libraries` (`--link-static` paths, then `--link-arg`s) linked with
/// wasi-libc into a module of C alone that exports `names`: what a program
/// on the runtime written in Coil is added to (`coil_wasm::coil_rt::C`). The
/// C library is the kit's.
pub fn link_c(libraries: &[PathBuf], args: &[String], names: &[String]) -> Result<Vec<u8>, String> {
    let has = |d: &Path| [C_LIBRARY, BUILTINS].iter().all(|f| d.join(f).is_file());
    let Some(dir) = kit_dirs(TRIPLE).into_iter().find(|d| has(d)) else {
        return Err(format!("`{C_LIBRARY}` and `{BUILTINS}` of the {TRIPLE} kit, to link C with (a coil release's kit has them; from sources, scripts/build_target_kit.py packs one)"));
    };
    let lld = crate::target::find_lld()?;
    let work = std::env::temp_dir().join(format!("coil-wasm-c-{}", std::process::id()));
    std::fs::create_dir_all(&work).map_err(|e| format!("cannot create `{}`: {e}", work.display()))?;
    let out = work.join("c.wasm");
    let mut cmd = std::process::Command::new(&lld);
    cmd.args(["-flavor", "wasm", "-z"]).arg(format!("stack-size={C_STACK}")).args(["--stack-first", "--no-entry", "--export-table", "--gc-sections", "-O3", "--strip-all"]);
    for n in names {
        cmd.arg(format!("--export={n}"));
    }
    cmd.args(libraries).arg(dir.join(C_LIBRARY)).arg(dir.join(BUILTINS)).args(args).arg("-o").arg(&out);
    let result = cmd.output().map_err(|e| format!("cannot run lld `{}`: {e}", lld.display()));
    let linked = result.and_then(|o| {
        if o.status.success() {
            std::fs::read(&out).map_err(|e| format!("cannot read `{}`: {e}", out.display()))
        } else {
            Err(format!("lld failed linking the program's C libraries ({}):\n{}", lld.display(), String::from_utf8_lossy(&o.stderr).trim_end()))
        }
    });
    let _ = std::fs::remove_dir_all(&work);
    linked
}

/// What `scripts/wasm/build_web_base.sh` puts in the Emscripten kit: the
/// module a program on the runtime written in Coil is added to
/// (scripts/wasm/web_base.c) with the script that loads it, and the same as
/// an object for emcc to link with a program's C libraries.
const WEB_BASE: [&str; 4] = ["coil-web.wasm", "coil-web.js", "coil-web.o", "coil-web-flags.txt"];
const WEB_THREADS_BASE: [&str; 4] = ["coil-web-threads.wasm", "coil-web-threads.js", "coil-web-threads.o", "coil-web-threads-flags.txt"];

/// The module for a program on the runtime written in Coil on Emscripten,
/// and its script: the kit's, or one emcc links with `libraries`
/// (`--link-static` paths, then `--link-arg`s) that exports each of
/// `symbols`, the C functions the program calls.
pub fn web_module(threads: bool, libraries: &[PathBuf], args: &[String], symbols: &[String]) -> Result<(Vec<u8>, String), String> {
    let [module, script, object, flags] = if threads { WEB_THREADS_BASE } else { WEB_BASE };
    let plain = libraries.is_empty() && args.is_empty() && symbols.is_empty();
    let needed: &[&str] = if plain { &[module, script] } else { &[object, flags] };
    let Some(dir) = kit_dirs(EMSCRIPTEN).into_iter().find(|d| needed.iter().all(|f| d.join(f).is_file())) else {
        return Err(format!("`{}` and `{}` of the {EMSCRIPTEN} kit (a coil release's kit has them; from sources, run scripts/wasm/build_web_base.sh)", needed[0], needed[1]));
    };
    if !plain {
        return emcc_link(&dir, flags, object, libraries, args, symbols);
    }
    let read = |name: &str| std::fs::read(dir.join(name)).map_err(|e| format!("cannot read `{}`: {e}", dir.join(name).display()));
    let text = String::from_utf8(read(script)?).map_err(|_| format!("`{}` is not UTF-8", dir.join(script).display()))?;
    Ok((read(module)?, text))
}

/// `object` of the kit in `dir` linked by emcc with the flags in `flags`
/// there, `libraries` and `args` (where `-sUSE_SDL=3` and the like go),
/// exporting each of `symbols` as well: the module and the script that
/// loads it (#3515). emcc is `COIL_EMCC`, else `emcc` on `PATH`; it brings
/// Emscripten's own C library.
fn emcc_link(dir: &Path, flags: &str, object: &str, libraries: &[PathBuf], args: &[String], symbols: &[String]) -> Result<(Vec<u8>, String), String> {
    let flags = dir.join(flags);
    let flags = std::fs::read_to_string(&flags).map_err(|e| format!("cannot read `{}`: {e}", flags.display()))?;
    let mut flags: Vec<String> = flags.lines().filter(|l| !l.is_empty()).map(str::to_string).collect();
    // The C functions join what the module exports. Through wasm-ld, not
    // EXPORTED_FUNCTIONS: there a name Emscripten's own JavaScript
    // libraries define (`SDL_Init`, of its SDL 1) would export that instead.
    flags.extend(symbols.iter().map(|s| format!("-Wl,--export={s}")));
    let emcc = std::env::var_os("COIL_EMCC").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "emcc.bat" } else { "emcc" }));
    let work = std::env::temp_dir().join(format!("coil-emcc-link-{}", std::process::id()));
    std::fs::create_dir_all(&work).map_err(|e| format!("cannot create `{}`: {e}", work.display()))?;
    let script = work.join("coil-web.js");
    let result = std::process::Command::new(&emcc)
        .args(&flags)
        .arg(dir.join(object))
        .args(libraries)
        .args(args)
        .arg("-o")
        .arg(&script)
        .output()
        .map_err(|e| format!("cannot run emcc `{}` (install emsdk and put it on PATH, or set COIL_EMCC): {e}", emcc.display()));
    let linked = result.and_then(|o| {
        if !o.status.success() {
            return Err(format!("emcc failed linking the program's C libraries:\n{}", String::from_utf8_lossy(&o.stderr).trim_end()));
        }
        let read = |p: &Path| std::fs::read(p).map_err(|e| format!("cannot read `{}`: {e}", p.display()));
        let module = read(&work.join("coil-web.wasm"))?;
        let script = String::from_utf8(read(&script)?).map_err(|_| "emcc wrote a script that is not UTF-8".to_string())?;
        Ok((module, script))
    });
    let _ = std::fs::remove_dir_all(&work);
    linked
}

/// The files an Emscripten package is: `output` names the page (`.html`),
/// the script (`.js`) or the module (`.wasm`), and the other two sit beside
/// it with its stem. The page is written only when `output` names one.
pub struct EmscriptenFiles {
    pub page: Option<PathBuf>,
    pub script: PathBuf,
    pub module: PathBuf,
}

impl EmscriptenFiles {
    pub fn of(output: &Path) -> Self {
        let page = output.extension().is_some_and(|e| e == "html").then(|| output.to_path_buf());
        EmscriptenFiles { page, script: output.with_extension("js"), module: output.with_extension("wasm") }
    }
}

/// The page an Emscripten package opens in a browser: a canvas (SDL and
/// other graphics draw in `#canvas`), the program's output, and the frame
/// loop. The page asks the runtime to drive `main`'s frames
/// (`coil_wasm_drive_frames`) before it starts, then runs one frame per
/// `requestAnimationFrame` until `coil_wasm_frame` says `main` is done.
pub fn page(title: &str, script: &str, threads: bool) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>
body {{ margin: 0; background: #111; color: #ddd; font: 14px ui-monospace, monospace; }}
canvas {{ display: block; margin: 0 auto; background: #000; }}
canvas:not([width]) {{ display: none; }}
#output {{ white-space: pre-wrap; padding: 8px 12px; margin: 0; }}
</style>
</head>
<body>
<canvas id="canvas" oncontextmenu="event.preventDefault()" tabindex="-1"></canvas>
<pre id="output"></pre>
<script>
var output = document.getElementById("output");
function show(line) {{ output.textContent += line + "\n"; }}
var Module = {{
  canvas: document.getElementById("canvas"),
  print: show,
  printErr: show,
  preRun: [function () {{ Module._coil_wasm_drive_frames(); }}],
  postRun: [function () {{
    function frame() {{
      if (Module._coil_wasm_frame() > 0) requestAnimationFrame(frame);
    }}
    requestAnimationFrame(frame);
  }}],
}};
</script>
{isolation}<script async src="{script}"></script>
</body>
</html>
"#,
        title = esc(title),
        script = esc(script),
        isolation = if threads { ISOLATION } else { "" },
    )
}

/// A threaded program's page (#3519): its threads share memory, which a
/// browser gives only to a page served cross-origin isolated. Without it the
/// page says which headers its server has to send.
const ISOLATION: &str = r#"<script>
if (!self.crossOriginIsolated) {
  show("This program runs threads, which share memory: serve this page with the headers\n" +
    "  Cross-Origin-Opener-Policy: same-origin\n" +
    "  Cross-Origin-Embedder-Policy: require-corp\n" +
    "(the browser gives shared memory only to a cross-origin isolated page).");
}
</script>
"#;

const WASM_MAGIC: &[u8; 8] = b"\0asm\x01\0\0\0";
const SECTION_IMPORT: u8 = 2;

/// The memory `module` imports, when it imports one: how many pages it
/// starts with and whether it is shared.
fn imported_memory(module: &[u8]) -> Result<Option<Limits>, String> {
    let mut r = Reader { bytes: module, at: WASM_MAGIC.len() };
    while r.at < module.len() {
        let (id, size) = (r.byte()?, r.u32()? as usize);
        let end = r.at.checked_add(size).filter(|&e| e <= module.len()).ok_or("truncated module")?;
        if id == SECTION_IMPORT {
            return read_imports(&module[r.at..end]);
        }
        r.at = end;
    }
    Ok(None)
}

/// Whether `module` imports a shared memory: a program that runs threads
/// (#3519).
pub fn shares_memory(module: &[u8]) -> bool {
    imported_memory(module).ok().flatten().is_some_and(|m| m.shared)
}

/// `script` (Emscripten's) with the memory it makes for `module` as large as
/// the module imports: a program with threads (#3519) imports its shared
/// memory, which the script creates (`new WebAssembly.Memory({initial:
/// N, …})`) at the size it was linked with, and packaging grew it.
/// Unchanged for a module that defines its memory.
pub fn fit_script_memory(script: &str, module: &[u8]) -> Result<String, String> {
    let Some(memory) = imported_memory(module)? else {
        return Ok(script.to_string());
    };
    const MAKE: &str = "new WebAssembly.Memory({initial:";
    let mut found = script.match_indices(MAKE).map(|(i, _)| i + MAKE.len());
    let (Some(at), None) = (found.next(), found.next()) else {
        return Err("the Emscripten script does not make the module's memory in one place (`new WebAssembly.Memory({initial:`)".to_string());
    };
    let digits = script[at..].bytes().take_while(u8::is_ascii_digit).count();
    let linked: u64 = script[at..at + digits].parse().map_err(|_| "the Emscripten script's initial memory is not a number of pages")?;
    Ok(format!("{}{}{}", &script[..at], linked.max(memory.min), &script[at + digits..]))
}

#[derive(Clone, Copy)]
struct Limits {
    min: u64,
    shared: bool,
}

fn read_imports(body: &[u8]) -> Result<Option<Limits>, String> {
    let mut r = Reader { bytes: body, at: 0 };
    let mut memory = None;
    for _ in 0..r.u32()? {
        for _ in 0..2 {
            let len = r.u32()? as usize;
            r.at += len;
        }
        match r.byte()? {
            0 => {
                r.u32()?;
            }
            1 => {
                r.byte()?;
                read_limits(&mut r)?;
            }
            2 => memory = Some(read_limits(&mut r)?),
            3 => {
                r.byte()?;
                r.byte()?;
            }
            4 => {
                r.byte()?;
                r.u32()?;
            }
            k => return Err(format!("unsupported import kind {k}")),
        }
    }
    Ok(memory)
}

fn read_limits(r: &mut Reader<'_>) -> Result<Limits, String> {
    let flags = r.byte()?;
    if flags & !3 != 0 {
        return Err(format!("unsupported memory (flags {flags:#x}: 64-bit)"));
    }
    let min = u64::from(r.u32()?);
    if flags & 1 != 0 {
        r.u32()?;
    }
    Ok(Limits { min, shared: flags & 2 != 0 })
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Result<u8, String> {
        let b = *self.bytes.get(self.at).ok_or("truncated module")?;
        self.at += 1;
        Ok(b)
    }

    fn u32(&mut self) -> Result<u32, String> {
        let mut v = 0u64;
        for shift in (0..35).step_by(7) {
            let b = self.byte()?;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return u32::try_from(v).map_err(|_| "bad LEB128".to_string());
            }
        }
        Err("bad LEB128".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A module that imports a function and a memory of `limits`.
    fn module(limits: &[u8]) -> Vec<u8> {
        let mut imports = vec![2];
        for (name, what) in [("thread-spawn", &[0u8, 1][..]), ("memory", limits)] {
            imports.extend_from_slice(b"\x03env");
            imports.push(name.len() as u8);
            imports.extend_from_slice(name.as_bytes());
            imports.extend_from_slice(what);
        }
        let mut m = WASM_MAGIC.to_vec();
        m.extend_from_slice(&[SECTION_IMPORT, imports.len() as u8]);
        m.extend_from_slice(&imports);
        m
    }

    #[test]
    fn a_threaded_script_makes_the_memory_the_module_needs() {
        // Shared, from 18 pages to 100.
        let shared = module(&[2, 3, 18, 100]);
        assert!(shares_memory(&shared));
        let script = "a();wasmMemory=new WebAssembly.Memory({initial:12,maximum:32768,shared:true});b()";
        let fitted = fit_script_memory(script, &shared).unwrap();
        assert_eq!(fitted, "a();wasmMemory=new WebAssembly.Memory({initial:18,maximum:32768,shared:true});b()");
        // A larger linked size stays; a module that defines its memory leaves
        // the script alone.
        let big = script.replace("initial:12", "initial:300");
        assert_eq!(fit_script_memory(&big, &shared).unwrap(), big);
        assert!(!shares_memory(&module(&[2, 0, 18])));
        assert!(!shares_memory(WASM_MAGIC));
        assert_eq!(fit_script_memory(script, WASM_MAGIC).unwrap(), script);
        assert!(fit_script_memory("no memory here", &shared).is_err());
    }
}

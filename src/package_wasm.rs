//! `coil package --target wasm32-wasip1`: one `.wasm` that runs the program
//! on the MIR interpreter under any WASI preview 1 host (wasmtime, Node).
//!
//! The runner is a `coil-embed` built for `wasm32-wasip1`. A WebAssembly
//! module cannot carry bytes after its end the way an ELF or PE file can, and
//! a WASI program cannot read its own module, so the package goes in as one
//! more active data segment, placed past the module's initial memory (whose
//! minimum grows to hold it). The runner finds it through its payload slot:
//! [`SLOT_MAGIC`] followed by the address and length, which packaging writes
//! into the runner's data before adding the segment.
//! See docs/internals/wasm.md, "Packaged programs".

use std::path::{Path, PathBuf};

/// The compiler gives a direct-call twin a fresh label after it has frozen
/// the source function table. Give it the usual label + 1 id in this
/// package's MIR, so both the Wasm emitter and the runner (including
/// stack fallback) resolve the same body. Never lend it its base's id:
/// an owning twin changes who releases the arguments, and a wide
/// return changes the number and ownership of the result words.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn twin_entries(bodies: &[compiler::native_mir::NativeBody], pcs: &mut std::collections::HashMap<String, u32>, trace: bool) {
    use compiler::native_mir::{MirInst, MirTy::HeapRef, is_generator, ty_of};
    use std::collections::{HashMap, HashSet};

    let pairs = trace && bodies.iter().any(|b| b.name.ends_with(common::WORDS_TWIN_SUFFIX));
    if !pairs && !bodies.iter().any(|b| b.name.ends_with(common::OWN_TWIN_SUFFIX)) {
        return;
    }
    let mut by_name = HashMap::new();
    let mut labels = HashSet::new();
    for b in bodies {
        if by_name.insert(b.name.as_str(), b).is_some() || b.entry.is_some_and(|l| !labels.insert(l)) {
            return;
        }
    }
    let mut used: HashSet<_> = pcs.values().copied().collect();
    let pairs = pairs && used.len() == pcs.len();
    let mut calls = HashMap::new();
    // Count all references, including function values and cleanup pads.
    // Every reference to a wide twin must be a checked direct pair call.
    let mut uses = HashMap::new();
    for b in bodies {
        if pairs {
            for target in b.mir.code_targets() {
                uses.entry(target).or_insert((0usize, 0usize)).0 += 1;
            }
        }
        for inst in b.mir.blocks.iter().flat_map(|block| &block.insts) {
            if let MirInst::Call { target, args, dest, dest_hi, dest_more } = inst {
                if let Some(hi) = dest_hi && !b.mir.opaque_words && dest != hi && args.is_empty() && dest_more.is_empty()
                    && b.mir.ty(*dest) == HeapRef && b.mir.ty(*hi) == HeapRef
                    && let Some((_, checked)) = uses.get_mut(target)
                {
                    *checked += 1;
                }
                // Each call's arity and whether it takes a second word.
                let shape = Some((args.len(), dest_hi.is_some()));
                let seen = calls.entry(*target).or_insert(shape);
                if *seen != shape || !dest_more.is_empty() {
                    *seen = None;
                }
            }
        }
    }
    for b in bodies {
        let words = pairs && b.name.ends_with(common::WORDS_TWIN_SUFFIX);
        let suffix = if words { common::WORDS_TWIN_SUFFIX } else { common::OWN_TWIN_SUFFIX };
        let Some(name) = b.name.strip_suffix(suffix) else { continue };
        let Some(base) = by_name.get(name) else { continue };
        let (Some(label), Some(parent)) = (b.entry, base.entry) else { continue };
        let Some(pc) = label.0.checked_add(1).filter(|&id| id != u32::MAX) else { continue };
        let (f, g) = (&b.mir, &base.mir);
        if pcs.contains_key(&b.name) || pcs.get(name).copied() != parent.0.checked_add(1) || label.0 <= parent.0
            || name.ends_with(common::WORDS_TWIN_SUFFIX) || name.ends_with(common::OWN_TWIN_SUFFIX)
        {
            continue;
        }
        if words {
            if let Some(&(refs, checked)) = uses.get(&label)
                && refs > 0 && refs == checked
                && g.name == name && g.params.is_empty() && g.ret_ty == Some(HeapRef)
                && g.ret_hi_ty.is_none() && g.ret_more_tys.is_empty()
                && !g.opaque_words && !is_generator(g) && g.verify().is_ok()
                && f.name == b.name && managed_pair(f) && used.insert(pc)
            {
                pcs.insert(b.name.clone(), pc);
            }
            continue;
        }
        // Direct calls of the same ABI, one result word or two (the
        // stack fallback reads the second as the base's). Layout-changing
        // wrappers, generator frames and standalone pads stay ineligible.
        if calls.get(&label) != Some(&Some((f.params.len(), f.ret_hi_ty.is_some()))) || f.name != g.name || f.ret_ty != g.ret_ty || f.ret_layout != g.ret_layout
            || f.ret_hi_ty != g.ret_hi_ty || !f.ret_more_tys.is_empty() || !g.ret_more_tys.is_empty()
            || f.home_base.is_some() || f.pair_twin.is_some() || is_generator(f)
            || !f.params.iter().map(|&v| ty_of(f, v)).eq(g.params.iter().map(|&v| ty_of(g, v)))
        {
            continue;
        }
        // The twin can have more cleanup homes than the borrowed body.
        // Its own pad must match the frame passed to coil_native_defer_pc.
        if f.verify().is_err() || f.cleanup.as_deref().is_some_and(|pad| pad.homes != f.homes || pad.verify().is_err())
            || !used.insert(pc)
        {
            continue;
        }
        pcs.insert(b.name.clone(), pc);
    }
}

/// Require the actual two-slot ABI and both heap owners on every exit.
/// No argument expansion, generator entry, or opaque frame is covered.
#[cfg(not(target_family = "wasm"))]
fn managed_pair(f: &compiler::native_mir::MirFunc) -> bool {
    use compiler::native_mir::{MirTy::HeapRef, Terminator, is_generator};
    if !f.params.is_empty() || f.opaque_words || f.emit_refusal.is_some()
        || f.ret_ty != Some(HeapRef) || f.ret_hi_ty != Some(HeapRef) || !f.ret_more_tys.is_empty()
        || f.home_base.is_some() || f.pair_twin.is_some() || f.cleanup.is_some()
        || is_generator(f) || f.verify().is_err()
    {
        return false;
    }
    let mut returns = false;
    for block in &f.blocks {
        if let Some(Terminator::Return { lo, hi, more }) = &block.term {
            let (Some(a), Some(b)) = (*lo, *hi) else { return false };
            if f.ty(a) != HeapRef || f.ty(b) != HeapRef || !more.is_empty() {
                return false;
            }
            returns = true;
        }
    }
    returns
}

/// The WASI target's triple, the one whose runner links C with lld.
pub const TRIPLE: &str = "wasm32-wasip1";

/// The Emscripten target's triple: a module and the JavaScript that loads
/// it.
pub const EMSCRIPTEN: &str = "wasm32-unknown-emscripten";

/// WASI with threads (wasi-threads, #3519): the runner imports a shared
/// memory and `wasi.thread-spawn`, and each thread is an instance of the
/// module on that memory.
pub const THREADS: &str = "wasm32-wasip1-threads";

/// The runner's file name in the target's kit directory.
const RUNNER: &str = "coil-embed.wasm";

/// Where `coil` looks for a target's kit ([`crate::target::kit_dirs`]).
fn kit_dirs(triple: &str) -> Vec<PathBuf> {
    crate::target::kit_dirs(triple)
}

/// What a runner linked with C libraries is made of (#3515): the runner's
/// code as a relocatable object, wasi-libc's start file and C library, and
/// the compiler's builtins (`scripts/wasm/build_runner_object.py`).
const RUNNER_OBJECT: &str = "coil-embed.o";
const START_FILE: &str = "crt1-command.o";
const C_LIBRARY: &str = "libc.a";
const BUILTINS: &str = "libcompiler_builtins.a";

/// The stack `rustc` gives the runner (`-z stack-size`): a linked runner
/// keeps it.
const RUNNER_STACK: u32 = 1 << 20;

/// The directory beside `runner` (the module `--runner` names or the kit's)
/// that holds the runner's object, start file and C library, else a kit
/// directory that does.
fn object_dir(runner: &Path) -> Result<PathBuf, String> {
    let beside = runner.parent().map(Path::to_path_buf);
    let has = |d: &Path| [RUNNER_OBJECT, START_FILE, C_LIBRARY, BUILTINS].iter().all(|f| d.join(f).is_file());
    if let Some(d) = beside.iter().chain(kit_dirs(TRIPLE).iter()).find(|d| has(d)) {
        return Ok(d.clone());
    }
    Err(format!(
        "linking C into a {TRIPLE} program needs the runner as an object: `{RUNNER_OBJECT}`, `{START_FILE}`, `{C_LIBRARY}` and `{BUILTINS}` beside `{}` or in the {TRIPLE} kit (a coil release's kit has them; from sources, run scripts/wasm/build_runner_object.py)",
        runner.display()
    ))
}

/// The names `module` exports.
fn export_names(module: &[u8]) -> Result<Vec<String>, String> {
    const SECTION_EXPORT: u8 = 7;
    let Some(sec) = read_sections(module)?.into_iter().find(|s| s.id == SECTION_EXPORT) else {
        return Ok(Vec::new());
    };
    let mut r = Reader { bytes: &module[..sec.body.end], at: sec.body.start };
    let n = r.u32()?;
    let mut names = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let len = r.u32()? as usize;
        let name = module.get(r.at..r.at + len).ok_or("truncated module")?;
        names.push(String::from_utf8_lossy(name).into_owned());
        r.at += len;
        r.byte()?;
        r.u32()?;
    }
    Ok(names)
}

/// The runner at `runner` linked again with `libraries` (`--link-static`
/// paths, then `--link-arg`s) through `lld`, as a module that exports what
/// the runner exports and each of `symbols`, the C functions the program
/// calls (#3515). The result is a runner the program merges into as usual.
pub fn link_runner(runner: &Path, runner_bytes: &[u8], lld: &Path, libraries: &[PathBuf], args: &[String], symbols: &[String]) -> Result<Vec<u8>, String> {
    let dir = object_dir(runner)?;
    let work = std::env::temp_dir().join(format!("coil-wasm-link-{}", std::process::id()));
    std::fs::create_dir_all(&work).map_err(|e| format!("cannot create `{}`: {e}", work.display()))?;
    let out = work.join("runner.wasm");
    let mut cmd = std::process::Command::new(lld);
    cmd.args(["-flavor", "wasm", "-z"]).arg(format!("stack-size={RUNNER_STACK}")).args(["--stack-first", "--gc-sections", "-O3", "--strip-all"]);
    // Everything the runner exports stays (memory, the table and `_start`
    // are not symbols of the link: `--export-if-defined` passes over them).
    for name in export_names(runner_bytes)? {
        cmd.arg(format!("--export-if-defined={name}"));
    }
    for s in symbols {
        cmd.arg(format!("--export={s}"));
    }
    cmd.arg(dir.join(START_FILE)).arg(dir.join(RUNNER_OBJECT)).args(libraries).arg(dir.join(C_LIBRARY)).arg(dir.join(BUILTINS)).args(args).arg("-o").arg(&out);
    let result = cmd.output().map_err(|e| format!("cannot run lld `{}`: {e}", lld.display()));
    let linked = result.and_then(|o| {
        if o.status.success() {
            std::fs::read(&out).map_err(|e| format!("cannot read `{}`: {e}", out.display()))
        } else {
            Err(format!("lld failed linking the runner with the program's C libraries ({}):\n{}", lld.display(), String::from_utf8_lossy(&o.stderr).trim_end()))
        }
    });
    let _ = std::fs::remove_dir_all(&work);
    let linked = linked?;
    if !is_wasm_runner(&linked) {
        return Err(format!("the runner linked from `{}` is not a `coil-embed` (its object and module come from different builds?)", dir.join(RUNNER_OBJECT).display()));
    }
    Ok(linked)
}

/// `libraries` (`--link-static` paths, then `--link-arg`s) linked with
/// wasi-libc into a module of C alone that exports `names`: what a program
/// on the runtime written in Coil is added to (`coil_wasm::coil_rt::C`). The
/// C library is the kit's.
pub fn link_c(libraries: &[PathBuf], args: &[String], names: &[String]) -> Result<Vec<u8>, String> {
    let has = |d: &Path| [C_LIBRARY, BUILTINS].iter().all(|f| d.join(f).is_file());
    let Some(dir) = kit_dirs(TRIPLE).into_iter().find(|d| has(d)) else {
        return Err(format!("`{C_LIBRARY}` and `{BUILTINS}` of the {TRIPLE} kit, to link C with (a coil release's kit has them; from sources, run scripts/wasm/build_runner_object.py)"));
    };
    let lld = crate::target::find_lld()?;
    let work = std::env::temp_dir().join(format!("coil-wasm-c-{}", std::process::id()));
    std::fs::create_dir_all(&work).map_err(|e| format!("cannot create `{}`: {e}", work.display()))?;
    let out = work.join("c.wasm");
    let mut cmd = std::process::Command::new(&lld);
    cmd.args(["-flavor", "wasm", "-z"]).arg(format!("stack-size={RUNNER_STACK}")).args(["--stack-first", "--no-entry", "--export-table", "--gc-sections", "-O3", "--strip-all"]);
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
        return emcc_link(&dir, flags, &[object], libraries, args, symbols);
    }
    let read = |name: &str| std::fs::read(dir.join(name)).map_err(|e| format!("cannot read `{}`: {e}", dir.join(name).display()));
    let text = String::from_utf8(read(script)?).map_err(|_| format!("`{}` is not UTF-8", dir.join(script).display()))?;
    Ok((read(module)?, text))
}

/// What `scripts/wasm/build_runner_object.py --triple
/// wasm32-unknown-emscripten` writes beside the Emscripten runner: the
/// flags rustc linked it with, one a line.
const EMCC_FLAGS: &str = "emcc-flags.txt";

/// The Emscripten runner at `runner` linked again by emcc with
/// `libraries` (`--link-static` paths, then `--link-arg`s, where
/// `-sUSE_SDL=3` and the like go), exporting each of `symbols` as well:
/// the module and the script that loads it (#3515). emcc is `COIL_EMCC`,
/// else `emcc` on `PATH`; it brings Emscripten's own C library.
pub fn link_runner_emscripten(runner: &Path, libraries: &[PathBuf], args: &[String], symbols: &[String]) -> Result<(Vec<u8>, String), String> {
    let has = |d: &Path| [RUNNER_OBJECT, BUILTINS, EMCC_FLAGS].iter().all(|f| d.join(f).is_file());
    let Some(dir) = runner.parent().map(Path::to_path_buf).into_iter().chain(kit_dirs(EMSCRIPTEN)).find(|d| has(d)) else {
        return Err(format!(
            "linking C into a {EMSCRIPTEN} program needs the runner as an object: `{RUNNER_OBJECT}`, `{BUILTINS}` and `{EMCC_FLAGS}` beside `{}` or in the {EMSCRIPTEN} kit (from sources, run scripts/wasm/build_runner_object.py --triple {EMSCRIPTEN})",
            runner.display()
        ));
    };
    let (module, script) = emcc_link(&dir, EMCC_FLAGS, &[RUNNER_OBJECT, BUILTINS], libraries, args, symbols)?;
    if !is_wasm_runner(&module) {
        return Err(format!("the runner linked from `{}` is not a `coil-embed` (its object and module come from different builds?)", dir.join(RUNNER_OBJECT).display()));
    }
    Ok((module, script))
}

/// `objects` of the kit in `dir` linked by emcc with the flags in `flags`
/// there and a
/// program's C (as [`link_runner_emscripten`] says): the module and the
/// script that loads it as `coil_embed.wasm`.
fn emcc_link(dir: &Path, flags: &str, objects: &[&str], libraries: &[PathBuf], args: &[String], symbols: &[String]) -> Result<(Vec<u8>, String), String> {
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
    let script = work.join("coil_embed.js");
    let result = std::process::Command::new(&emcc)
        .args(&flags)
        .arg(dir.join(objects[0]))
        .args(libraries)
        .args(objects[1..].iter().map(|o| dir.join(o)))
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
        let module = read(&work.join("coil_embed.wasm"))?;
        let script = String::from_utf8(read(&script)?).map_err(|_| "emcc wrote a script that is not UTF-8".to_string())?;
        Ok((module, script))
    });
    let _ = std::fs::remove_dir_all(&work);
    linked
}

/// `runner` (linked with the program's C libraries) with a call stub for
/// each C signature the program's `bodies` call with and each of
/// `functions` (`(stem, symbol)`) in its table, and the table of both the
/// runner installs (`coil_wasm::add_c_calls`).
pub fn add_c_calls(runner: &[u8], bodies: &[compiler::native_mir::NativeBody], layouts: &[common::CStructLayout], functions: &[(String, String)]) -> Result<(Vec<u8>, Vec<u8>), String> {
    use compiler::native_mir::MirInst;
    let ty = |w: u32| {
        let (t, aux) = common::decode_tag_operand(w);
        machine::FfiType::from_tag(t, aux)
    };
    let layouts: Vec<machine::CStructLayout> = layouts.iter().map(machine::CStructLayout::from_archive).collect();
    let mut sigs: Vec<machine::StubSig> = Vec::new();
    // Each callback signature an argument takes (`tag::CALLBACK`'s aux).
    let mut callbacks: Vec<u32> = Vec::new();
    // Each C function's stub, when the program calls it with one signature.
    let mut used: std::collections::HashMap<&str, Option<usize>> = std::collections::HashMap::new();
    for b in bodies {
        for inst in b.mir.blocks.iter().flat_map(|b| &b.insts) {
            let MirInst::ExternCall { sig, .. } = inst else { continue };
            for &w in sig.params.iter().chain(sig.variadic.iter().flatten()) {
                let (t, aux) = common::decode_tag_operand(w);
                if t == common::tag::CALLBACK && !callbacks.contains(&aux) {
                    callbacks.push(aux);
                }
            }
            let fixed: Vec<machine::FfiType> = sig.params.iter().map(|&w| ty(w)).collect();
            let rest: Option<Vec<machine::FfiType>> = sig.variadic.as_ref().map(|all| all.iter().skip(fixed.len()).map(|&w| machine::promote_variadic_arg_type(ty(w))).collect());
            let s = machine::StubSig::of(&fixed, rest.as_deref(), ty(sig.ret), &layouts).map_err(|e| format!("calling C `{}` on {TRIPLE}: {e}", sig.symbol))?;
            let k = match sigs.iter().position(|t| *t == s) {
                Some(k) => k,
                None => {
                    sigs.push(s);
                    sigs.len() - 1
                }
            };
            // `None` for a function called with more than one signature.
            let one = used.entry(sig.symbol.as_str()).or_insert(Some(k));
            if *one != Some(k) {
                *one = None;
            }
        }
    }
    let keys: Vec<String> = sigs.iter().map(machine::StubSig::key).collect();
    let stubs: Vec<coil_wasm::CStub<'_>> = sigs
        .iter()
        .zip(&keys)
        .map(|(s, key)| coil_wasm::CStub { key, params: &s.params, variadic: s.variadic.as_deref(), ret: s.ret.as_ref() })
        .collect();
    let functions: Vec<coil_wasm::CFunction<'_>> = functions.iter().map(|(stem, symbol)| coil_wasm::CFunction { stem, symbol, stub: used.get(symbol.as_str()).copied().flatten() }).collect();
    coil_wasm::add_c_calls(runner, &stubs, &functions, &callbacks)
}

/// The `coil-embed` for `triple`: `--runner`, else the kit's.
pub fn find_runner(triple: &str, runner: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(r) = runner {
        return Ok(r.to_path_buf());
    }
    let dirs = kit_dirs(triple);
    if let Some(found) = dirs.iter().map(|d| d.join(RUNNER)).find(|p| p.is_file()) {
        return Ok(found);
    }
    let looked: Vec<String> = dirs.iter().map(|d| format!("  {}", d.join(RUNNER).display())).collect();
    Err(format!(
        "no `{RUNNER}` for {triple}; install the {triple} target or pass `--runner PATH`. Looked in:\n{}",
        looked.join("\n")
    ))
}

/// The Emscripten kit's runner with threads (`coil package --threads`,
/// #3519): web workers for threads, on a shared memory.
pub fn find_threads_runner() -> Result<PathBuf, String> {
    let dirs = kit_dirs(EMSCRIPTEN);
    if let Some(found) = dirs.iter().map(|d| d.join(THREADS_RUNNER)).find(|p| p.is_file()) {
        return Ok(found);
    }
    let looked: Vec<String> = dirs.iter().map(|d| format!("  {}", d.join(THREADS_RUNNER).display())).collect();
    Err(format!("no `{THREADS_RUNNER}` for {EMSCRIPTEN}; install the {EMSCRIPTEN} target or pass `--runner PATH`. Looked in:\n{}", looked.join("\n")))
}

/// The threaded runner's file name in the Emscripten kit, with its script
/// (`coil-embed-threads.js`) beside it.
const THREADS_RUNNER: &str = "coil-embed-threads.wasm";

/// The runner at `runner_path`, checked to be an unpackaged `coil-embed`
/// for `triple`: an Emscripten runner imports from its JavaScript, a WASI
/// one does not.
pub fn read_runner(triple: &str, runner_path: &Path) -> Result<Vec<u8>, String> {
    let shown = runner_path.display();
    let runner = std::fs::read(runner_path).map_err(|e| format!("cannot read runner `{shown}`: {e}"))?;
    let threads = imports_from(&runner, THREADS_MODULE);
    let emscripten = !threads && imports_from(&runner, EMSCRIPTEN_MODULE);
    if !is_wasm_runner(&runner) || emscripten != (triple == EMSCRIPTEN) || threads != (triple == THREADS) {
        return Err(format!("runner `{shown}` is not an unpackaged `coil-embed` built for {triple}"));
    }
    Ok(runner)
}

/// The module an Emscripten runner's own imports come from (its
/// JavaScript gives them); a WASI runner imports from WASI alone.
const EMSCRIPTEN_MODULE: &[u8] = b"env";

/// The module a threaded WASI runner imports `thread-spawn` from; a
/// runner without threads imports nothing from it.
const THREADS_MODULE: &[u8] = b"wasi";

/// Whether `module` imports anything from the module named `from`.
fn imports_from(module: &[u8], from: &[u8]) -> bool {
    fn scan(module: &[u8], from: &[u8]) -> Result<bool, String> {
        const SECTION_IMPORT: u8 = 2;
        let sections = read_sections(module)?;
        let Some(s) = sections.iter().find(|s| s.id == SECTION_IMPORT) else { return Ok(false) };
        let mut r = Reader { bytes: &module[s.body.clone()], at: 0 };
        let limits = |r: &mut Reader<'_>| -> Result<(), String> {
            let flags = r.byte()?;
            r.u32()?;
            if flags & 1 != 0 {
                r.u32()?;
            }
            Ok(())
        };
        for _ in 0..r.u32()? {
            let len = r.u32()? as usize;
            if r.bytes.get(r.at..r.at + len) == Some(from) {
                return Ok(true);
            }
            r.at += len;
            let len = r.u32()? as usize;
            r.at += len;
            match r.byte()? {
                0 => {
                    r.u32()?;
                }
                1 => {
                    r.byte()?;
                    limits(&mut r)?;
                }
                2 => limits(&mut r)?,
                3 => {
                    r.byte()?;
                    r.byte()?;
                }
                4 => {
                    r.byte()?;
                    r.u32()?;
                }
                k => return Err(format!("import kind {k}")),
            }
        }
        Ok(false)
    }
    scan(module, from).unwrap_or(false)
}

/// The JavaScript Emscripten wrote beside `runner` (`coil-embed.js`, or
/// the runner's own stem's): it loads the module and gives it its
/// imports.
pub fn runner_script(runner: &Path) -> Result<PathBuf, String> {
    let dir = runner.parent().unwrap_or(Path::new("."));
    let stem = runner.file_stem().and_then(|s| s.to_str()).unwrap_or("coil-embed");
    let names = [format!("{stem}.js"), stem.replace('_', "-") + ".js", "coil-embed.js".to_string()];
    names.iter().map(|n| dir.join(n)).find(|p| p.is_file()).ok_or_else(|| {
        format!("no `coil-embed.js` beside the {EMSCRIPTEN} runner `{}`: Emscripten writes it with the module (a coil release's kit has both)", runner.display())
    })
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
/// loop. The page asks the runner to drive `main`'s frames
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

/// The start of `coil-embed`'s payload slot in its data: the magic, then the
/// package's address and length as little-endian `u32`s. Kept reversed so
/// that `coil`'s own data never holds it forwards.
const SLOT_MAGIC_REVERSED: &[u8; 16] = b"1v:gkp-msaw-lioc";

/// The start of `coil-embed`'s code slot: where the table of the program's
/// compiled code is (`coil_wasm::code_table`), as for the payload slot.
const CODE_SLOT_MAGIC_REVERSED: &[u8; 16] = b"1v:doc-msaw-lioc";

/// The magic of the runner's slot that says the program exports its
/// `extern fn`s (`coil-embed`'s `EXPORTS`), reversed as the others are.
const EXPORTS_SLOT_MAGIC_REVERSED: &[u8; 16] = b"1v:pxe-msaw-lioc";

/// The magic of the runner's slot for the table of what packaging linked
/// into it (`coil-embed`'s `LINK`, #3515), reversed as the others are.
const LINK_SLOT_MAGIC_REVERSED: &[u8; 16] = b"1v:iff-msaw-lioc";

/// What an unpatched slot holds after the magic: no package.
const SLOT_EMPTY: [u8; 8] = [0x4c, 0x49, 0x4f, 0x43, 0xff, 0xff, 0xff, 0xff];

const WASM_MAGIC: &[u8; 8] = b"\0asm\x01\0\0\0";
const PAGE: u64 = 65536;
const SECTION_TYPE: u8 = 1;
const SECTION_IMPORT: u8 = 2;
const SECTION_FUNCTION: u8 = 3;
const SECTION_MEMORY: u8 = 5;
const SECTION_START: u8 = 8;
const SECTION_ELEM: u8 = 9;
const SECTION_CODE: u8 = 10;
const SECTION_DATA: u8 = 11;
const SECTION_DATA_COUNT: u8 = 12;

fn slot_magic() -> [u8; 16] {
    forwards(SLOT_MAGIC_REVERSED)
}

fn forwards(reversed: &[u8; 16]) -> [u8; 16] {
    let mut m = *reversed;
    m.reverse();
    m
}

/// `runner` (a `coil-embed` for `wasm32-wasip1`) with `package` in its
/// memory, and the table of its compiled code `code` before it when there
/// is any: the module to write as the packaged program. The table goes
/// first, at the end of the runner's initial memory, where the compiled code
/// that reads data in it expects it (`coil_wasm::code_table`). The table of
/// what packaging linked, `link` (`coil_wasm::add_c_calls`), follows the
/// package when there is one.
pub fn embed_package(runner: &[u8], package: &[u8], code: &[u8], link: &[u8]) -> Result<Vec<u8>, String> {
    // The package follows the table, 16-byte aligned, and the link table
    // the package.
    let package_off = code.len().next_multiple_of(16);
    let link_off = (package_off + package.len()).next_multiple_of(16);
    let mut joined;
    let payload = if code.is_empty() && link.is_empty() {
        package
    } else {
        joined = code.to_vec();
        joined.resize(package_off, 0);
        joined.extend_from_slice(package);
        if !link.is_empty() {
            joined.resize(link_off, 0);
            joined.extend_from_slice(link);
        }
        &joined[..]
    };
    if !runner.starts_with(WASM_MAGIC) {
        return Err("not a WebAssembly module (version 1)".to_string());
    }
    let sections = read_sections(runner)?;
    // A runner with threads imports its memory, shared between the
    // module's instances (one per thread), instead of defining it.
    let imports = sections.iter().find(|s| s.id == SECTION_IMPORT).map(|s| read_imports(&runner[s.body.clone()])).transpose()?;
    let mut limits = match sections.iter().find(|s| s.id == SECTION_MEMORY) {
        Some(memory) => read_memory(&runner[memory.body.clone()])?,
        None => imports.as_ref().and_then(|i| i.memory.as_ref()).map(|m| m.limits).ok_or("the module has no memory")?,
    };
    // The package sits at the end of the initial memory, on a fresh page:
    // the allocator's heap ends where that memory ended at link time
    // (`__heap_end`), and grows past the new minimum with `memory.grow`.
    // A shared memory keeps one more word there: the flag that says the
    // package was copied in (each instance runs the start function).
    let at = limits.min.checked_mul(PAGE).ok_or("memory too large")?;
    let flag_word = if limits.shared { 4 } else { 0 };
    let pages = (payload.len() as u64 + flag_word).div_ceil(PAGE).max(1);
    limits.min += pages;
    if limits.min * PAGE > u64::from(u32::MAX) + 1 {
        return Err("the program does not fit in a 4 GiB wasm32 memory".to_string());
    }
    if let Some(max) = limits.max
        && limits.min > max
    {
        return Err(format!("the module's memory is capped at {max} pages; the program needs {}", limits.min));
    }
    let at = u32::try_from(at).map_err(|_| "memory too large")?;
    let len = u32::try_from(package.len()).map_err(|_| "the program is larger than 4 GiB")?;
    let payload_len = u32::try_from(payload.len()).map_err(|_| "the program is larger than 4 GiB")?;
    let flag_at = u32::try_from(limits.min * PAGE - 4).map_err(|_| "memory too large")?;

    // In a shared memory the package is a passive segment that a new start
    // function copies in once, then the runner's own start function (its
    // `__wasm_init_memory`, which guards its own segments the same way).
    let count_in = |id: u8| -> Result<u32, String> { sections.iter().find(|s| s.id == id).map_or(Ok(0), |s| Reader { bytes: &runner[s.body.clone()], at: 0 }.u32()) };
    let data_segments = count_in(SECTION_DATA)?;
    let init_type = count_in(SECTION_TYPE)?;
    let init_fn = imports.as_ref().map_or(0, |i| i.functions) + count_in(SECTION_FUNCTION)?;
    let old_start = sections.iter().find(|s| s.id == SECTION_START).map(|s| Reader { bytes: &runner[s.body.clone()], at: 0 }.u32()).transpose()?;

    let mut out = Vec::with_capacity(runner.len() + payload.len() + 64);
    out.extend_from_slice(WASM_MAGIC);
    let mut wrote_data = false;
    let mut wrote_start = false;
    let mut wrote_code = false;
    for s in &sections {
        let body = &runner[s.body.clone()];
        // Each section is written in its place; a start section the runner
        // lacks goes before the first section that follows it.
        if limits.shared && !wrote_start && matches!(s.id, SECTION_ELEM | SECTION_DATA_COUNT | SECTION_CODE | SECTION_DATA) {
            let mut new = Vec::new();
            leb_u32(&mut new, init_fn);
            write_section(&mut out, SECTION_START, &new);
            wrote_start = true;
        }
        match s.id {
            SECTION_MEMORY => write_section(&mut out, s.id, &write_memory(&limits)),
            SECTION_IMPORT if limits.shared => {
                let imports = imports.as_ref().ok_or("the module has no imports")?;
                let memory = imports.memory.as_ref().ok_or("the module imports no memory")?;
                let mut new = body[..memory.limits_at.start].to_vec();
                new.extend_from_slice(&write_limits(&limits));
                new.extend_from_slice(&body[memory.limits_at.end..]);
                write_section(&mut out, s.id, &new);
            }
            SECTION_TYPE if limits.shared => {
                let mut new = Vec::new();
                leb_u32(&mut new, init_type + 1);
                new.extend_from_slice(&body[Reader { bytes: body, at: 0 }.after_u32()?..]);
                new.extend_from_slice(&[0x60, 0, 0]);
                write_section(&mut out, s.id, &new);
            }
            SECTION_FUNCTION if limits.shared => {
                let mut new = Vec::new();
                leb_u32(&mut new, count_in(SECTION_FUNCTION)? + 1);
                new.extend_from_slice(&body[Reader { bytes: body, at: 0 }.after_u32()?..]);
                leb_u32(&mut new, init_type);
                write_section(&mut out, s.id, &new);
            }
            SECTION_START if limits.shared => {
                let mut new = Vec::new();
                leb_u32(&mut new, init_fn);
                write_section(&mut out, s.id, &new);
                wrote_start = true;
            }
            SECTION_CODE if limits.shared => {
                let mut new = Vec::new();
                leb_u32(&mut new, count_in(SECTION_CODE)? + 1);
                new.extend_from_slice(&body[Reader { bytes: body, at: 0 }.after_u32()?..]);
                let f = init_memory(flag_at, at, payload_len, data_segments, old_start);
                leb_u32(&mut new, f.len() as u32);
                new.extend_from_slice(&f);
                write_section(&mut out, s.id, &new);
                wrote_code = true;
            }
            SECTION_DATA => {
                let mut r = Reader { bytes: body, at: 0 };
                let count = r.u32()?;
                let mut new = Vec::with_capacity(body.len() + payload.len() + 16);
                leb_u32(&mut new, count + 1);
                new.extend_from_slice(&body[r.at..]);
                if limits.shared {
                    // Passive.
                    new.push(1);
                } else {
                    // Active, memory 0, at `i32.const at`.
                    new.push(0);
                    new.push(0x41);
                    leb_i32(&mut new, at as i32);
                    new.push(0x0b);
                }
                leb_u32(&mut new, payload_len);
                new.extend_from_slice(payload);
                write_section(&mut out, s.id, &new);
                wrote_data = true;
            }
            SECTION_DATA_COUNT => {
                let count = Reader { bytes: body, at: 0 }.u32()?;
                let mut new = Vec::new();
                leb_u32(&mut new, count + 1);
                write_section(&mut out, s.id, &new);
            }
            _ => write_section(&mut out, s.id, body),
        }
    }
    if limits.shared && !(wrote_code && sections.iter().any(|s| s.id == SECTION_DATA_COUNT)) {
        return Err("the module has no code or data count section (not a `coil-embed` runner)".to_string());
    }
    if !wrote_data {
        return Err("the module has no data section (not a `coil-embed` runner)".to_string());
    }
    if code.is_empty() {
        patch_slot(&mut out, &slot_magic(), at, len)?;
    } else {
        patch_slot(&mut out, &slot_magic(), at + package_off as u32, len)?;
        patch_slot(&mut out, &forwards(CODE_SLOT_MAGIC_REVERSED), at, code.len() as u32).map_err(|e| e.replace("payload slot", "code slot"))?;
    }
    if !link.is_empty() {
        patch_slot(&mut out, &forwards(LINK_SLOT_MAGIC_REVERSED), at + link_off as u32, link.len() as u32)
            .map_err(|_| "the runner cannot call C (use the `coil-embed.wasm` of this coil's release, or build it again from its sources)".to_string())?;
    }
    Ok(out)
}

/// Whether `module` imports a shared memory: a runner, or a program packaged
/// with one, that runs threads (#3519).
pub fn shares_memory(module: &[u8]) -> bool {
    let Ok(sections) = read_sections(module) else { return false };
    sections.iter().find(|s| s.id == SECTION_IMPORT).and_then(|s| read_imports(&module[s.body.clone()]).ok()).and_then(|i| i.memory).is_some_and(|m| m.limits.shared)
}

/// `script` (an Emscripten runner's) with the memory it makes for `module`
/// as large as the module imports: a threaded runner (#3519) imports its
/// shared memory, which the script creates (`new WebAssembly.Memory({initial:
/// N, …})`) at the size the runner was linked with, and packaging grew it.
/// Unchanged for a module that defines its memory.
pub fn fit_script_memory(script: &str, module: &[u8]) -> Result<String, String> {
    let sections = read_sections(module)?;
    let Some(memory) = sections.iter().find(|s| s.id == SECTION_IMPORT).map(|s| read_imports(&module[s.body.clone()])).transpose()?.and_then(|i| i.memory) else {
        return Ok(script.to_string());
    };
    const MAKE: &str = "new WebAssembly.Memory({initial:";
    let mut found = script.match_indices(MAKE).map(|(i, _)| i + MAKE.len());
    let (Some(at), None) = (found.next(), found.next()) else {
        return Err("the Emscripten script does not make the module's memory in one place (`new WebAssembly.Memory({initial:`)".to_string());
    };
    let digits = script[at..].bytes().take_while(u8::is_ascii_digit).count();
    let linked: u64 = script[at..at + digits].parse().map_err(|_| "the Emscripten script's initial memory is not a number of pages")?;
    Ok(format!("{}{}{}", &script[..at], linked.max(memory.limits.min), &script[at + digits..]))
}

/// Mark packaged `module` as exporting `n` `extern fn`s: its runner keeps
/// the runtime once `main` returned, for the host's calls.
pub fn mark_exports(module: &mut [u8], n: u32) -> Result<(), String> {
    patch_slot(module, &forwards(EXPORTS_SLOT_MAGIC_REVERSED), 1, n)
        .map_err(|_| "the runner cannot export `extern fn`s (use the `coil-embed.wasm` of this coil's release, or build it again from its sources)".to_string())
}

/// Write an address and length into the runner's slot that starts with
/// `magic`.
fn patch_slot(module: &mut [u8], magic: &[u8; 16], at: u32, len: u32) -> Result<(), String> {
    let mut found = module.windows(magic.len()).enumerate().filter(|(_, w)| *w == magic).map(|(i, _)| i);
    let (Some(i), None) = (found.next(), found.next()) else {
        return Err("the runner has no single payload slot (not a `coil-embed` built for wasm32-wasip1)".to_string());
    };
    let slot = module.get_mut(i + magic.len()..i + magic.len() + 8).ok_or("truncated runner slot")?;
    if slot != SLOT_EMPTY {
        return Err("the runner is already a packaged program; use an unpackaged `coil-embed`".to_string());
    }
    slot[..4].copy_from_slice(&at.to_le_bytes());
    slot[4..].copy_from_slice(&len.to_le_bytes());
    Ok(())
}

/// Whether `bytes` is a `coil-embed` for wasm with no program yet.
pub fn is_wasm_runner(bytes: &[u8]) -> bool {
    let magic = slot_magic();
    bytes.starts_with(WASM_MAGIC)
        && bytes.windows(magic.len() + 8).any(|w| w[..magic.len()] == magic && w[magic.len()..] == SLOT_EMPTY)
}

struct Section {
    id: u8,
    body: std::ops::Range<usize>,
}

fn read_sections(module: &[u8]) -> Result<Vec<Section>, String> {
    let mut r = Reader { bytes: module, at: WASM_MAGIC.len() };
    let mut out = Vec::new();
    while r.at < module.len() {
        let id = r.byte()?;
        let size = r.u32()? as usize;
        let start = r.at;
        let end = start.checked_add(size).filter(|&e| e <= module.len()).ok_or("truncated module")?;
        out.push(Section { id, body: start..end });
        r.at = end;
    }
    Ok(out)
}

#[derive(Clone, Copy)]
struct Limits {
    min: u64,
    max: Option<u64>,
    /// A shared memory (threads); always has a `max`.
    shared: bool,
}

/// What packaging needs from a module's imports: how many functions it
/// imports (the module's own are numbered after them), and its memory
/// when it imports one, with where that import's limits are in the
/// section's body.
struct Imports {
    functions: u32,
    memory: Option<ImportedMemory>,
}

struct ImportedMemory {
    limits: Limits,
    limits_at: std::ops::Range<usize>,
}

fn read_imports(body: &[u8]) -> Result<Imports, String> {
    let mut r = Reader { bytes: body, at: 0 };
    let mut out = Imports { functions: 0, memory: None };
    for _ in 0..r.u32()? {
        for _ in 0..2 {
            let len = r.u32()? as usize;
            r.at += len;
        }
        match r.byte()? {
            0 => {
                r.u32()?;
                out.functions += 1;
            }
            1 => {
                r.byte()?;
                read_limits(&mut r)?;
            }
            2 => {
                let start = r.at;
                let limits = read_limits(&mut r)?;
                out.memory = Some(ImportedMemory { limits, limits_at: start..r.at });
            }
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
    Ok(out)
}

fn read_limits(r: &mut Reader<'_>) -> Result<Limits, String> {
    let flags = r.byte()?;
    if flags & !3 != 0 {
        return Err(format!("unsupported memory (flags {flags:#x}: 64-bit)"));
    }
    let min = u64::from(r.u32()?);
    let max = if flags & 1 != 0 { Some(u64::from(r.u32()?)) } else { None };
    Ok(Limits { min, max, shared: flags & 2 != 0 })
}

fn write_limits(limits: &Limits) -> Vec<u8> {
    let mut out = vec![u8::from(limits.max.is_some()) | (u8::from(limits.shared) << 1)];
    leb_u32(&mut out, limits.min as u32);
    if let Some(max) = limits.max {
        leb_u32(&mut out, max as u32);
    }
    out
}

/// The body of the start function of a module with a shared memory: the
/// first instance to run it copies the package in (data segment `segment`,
/// `len` bytes to `at`), as the flag word at `flag_at` records; then the
/// runner's own start function `then`.
fn init_memory(flag_at: u32, at: u32, len: u32, segment: u32, then: Option<u32>) -> Vec<u8> {
    let mut f = vec![0];
    let i32_const = |f: &mut Vec<u8>, v: u32| {
        f.push(0x41);
        leb_i32(f, v as i32);
    };
    i32_const(&mut f, flag_at);
    i32_const(&mut f, 0);
    i32_const(&mut f, 1);
    // i32.atomic.rmw.cmpxchg align=4 offset=0; i32.eqz; if
    f.extend_from_slice(&[0xfe, 0x48, 2, 0, 0x45, 0x04, 0x40]);
    i32_const(&mut f, at);
    i32_const(&mut f, 0);
    i32_const(&mut f, len);
    // memory.init segment 0; end
    f.extend_from_slice(&[0xfc, 8]);
    leb_u32(&mut f, segment);
    f.extend_from_slice(&[0, 0x0b]);
    if let Some(then) = then {
        f.push(0x10);
        leb_u32(&mut f, then);
    }
    f.push(0x0b);
    f
}

fn read_memory(body: &[u8]) -> Result<Limits, String> {
    let mut r = Reader { bytes: body, at: 0 };
    if r.u32()? != 1 {
        return Err("the module does not have exactly one memory".to_string());
    }
    let limits = read_limits(&mut r)?;
    if limits.shared {
        return Err("unsupported memory: a shared memory the module defines".to_string());
    }
    Ok(limits)
}

fn write_memory(limits: &Limits) -> Vec<u8> {
    let mut out = vec![1];
    out.extend_from_slice(&write_limits(limits));
    out
}

fn write_section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    leb_u32(out, u32::try_from(body.len()).expect("section too large"));
    out.extend_from_slice(body);
}

fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn leb_i32(out: &mut Vec<u8>, mut v: i32) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
        out.push(if done { b } else { b | 0x80 });
        if done {
            return;
        }
    }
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

    /// Where what follows the LEB128 count at the start is.
    fn after_u32(mut self) -> Result<usize, String> {
        self.u32()?;
        Ok(self.at)
    }
}

// Optional synchronous-drop proof. Keep the table's start and every code offset.
// Old runners lack this slot and receive the original unmodified code.
pub fn with_proof(mut runner: Vec<u8>, mut code: Vec<u8>, mir: &[u8]) -> (Vec<u8>, Vec<u8>) {
    if let Some(proof) = coil_mir_interp::nonpark::offer(mir, &code)
        && let (Ok(n), Ok(m)) = (u32::try_from(code.len()), u32::try_from(proof.len()))
        && n.checked_add(m).is_some()
        && patch_slot(&mut runner, b"coil-wasm-npk:v1", n, m).is_ok()
    {
        code.extend_from_slice(&proof);
    }
    (runner, code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn owning_entry_has_its_own_dispatch_id_and_the_original_source_id() {
        use compiler::native_mir::{Label, MirFunc, MirInst, MirTy, NativeBody, Terminator, ValueId, archive};
        use std::collections::HashMap;

        let mut f = MirFunc::new("take");
        f.params.push(ValueId(0));
        f.types.push(MirTy::HeapRef);
        f.ret_ty = Some(MirTy::HeapRef);
        f.blocks[0].term = Some(Terminator::Return { lo: Some(ValueId(0)), hi: None, more: vec![] });
        let twin = NativeBody { name: "take$own".into(), entry: Some(Label(7)), mir: f.clone() };
        let base = NativeBody { name: "take".into(), entry: Some(Label(2)), mir: f.clone() };
        f.types.push(MirTy::HeapRef);
        f.blocks[0].insts.push(MirInst::Call {
            target: Label(7), args: vec![ValueId(0)], dest: ValueId(1), dest_hi: None, dest_more: vec![],
        });
        f.blocks[0].term = Some(Terminator::Return { lo: Some(ValueId(1)), hi: None, more: vec![] });
        let caller = NativeBody { name: "caller".into(), entry: Some(Label(5)), mir: f };
        let bodies = [base, caller, twin];
        let ids = HashMap::from([("take".into(), 3), ("caller".into(), 6)]);
        let mut pcs = ids.clone();
        twin_entries(&bodies, &mut pcs, false);
        let (_, decoded) = archive::decode(&archive::encode(&bodies, &pcs, &[])).unwrap();
        assert_eq!(decoded["take$own"], 8);
        assert_eq!(decoded["take"], 3);
        assert_eq!(common::site_body_id(&decoded, "take$own"), Some(3));

        let refused = |b: &[NativeBody], mut entries: HashMap<String, u32>| {
            let before = entries.clone();
            twin_entries(b, &mut entries, false);
            assert_eq!(entries, before);
        };
        let mut collision = ids.clone();
        collision.insert("reserved".into(), 8);
        refused(&bodies, collision);
        refused(&bodies[1..], ids.clone());
        let mut changed = bodies.clone();
        changed[2].mir.types[0] = MirTy::I64;
        refused(&changed, ids.clone());
        let mut changed = bodies.clone();
        changed[2].entry = Some(Label(5));
        refused(&changed, ids.clone());
        let mut changed = bodies.clone();
        changed[1].mir.blocks[0].insts.clear();
        refused(&changed, ids);
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn managed_pair_needs_an_unambiguous_entry_and_two_typed_owners() {
        use compiler::native_mir::{self, MirInst, MirTy, NativeBody, archive};
        use std::collections::HashMap;

        comptime::install();
        let mut p = compiler::Pipeline::new();
        p.bind_workspace_language_roots();
        p.grant_all();
        p.set_memory(common::MemoryStrategy::MarkSweep);
        p.set_call_fold(false);
        native_mir::start_native_capture();
        let compiled = p.compile_src(include_str!("../scripts/wasm_yield_census.coil"));
        let bodies = native_mir::take_native_capture();
        compiled.expect("compile generator pair");
        let ids: HashMap<_, _> = p.program_debug_full().fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
        let index = |name: &str| bodies.iter().position(|b| b.name == name).expect("captured body");
        let twin = index("pair$words");
        let label = bodies[twin].entry.unwrap();
        let pc = label.0 + 1;
        let mut pcs = ids.clone();
        twin_entries(&bodies, &mut pcs, true);
        let (_, decoded) = archive::decode(&archive::encode(&bodies, &pcs, &[])).unwrap();
        assert_eq!(decoded["pair$words"], pc);
        assert_ne!(pc, decoded["pair"]);
        assert_eq!(common::site_body_id(&decoded, "pair$words"), Some(ids["pair"]));

        let refused = |bs: &[NativeBody], mut entries: HashMap<String, u32>, trace| {
            twin_entries(bs, &mut entries, trace);
            assert!(!entries.contains_key("pair$words"));
        };
        refused(&bodies, ids.clone(), false);
        let mut missing = ids.clone();
        missing.remove("pair");
        refused(&bodies, missing, true);
        let mut duplicate = ids.clone();
        duplicate.insert("ambiguous".into(), ids["pair"]);
        refused(&bodies, duplicate, true);
        let mut collision = ids.clone();
        collision.insert("occupied".into(), pc);
        refused(&bodies, collision, true);
        let mut changed = bodies.clone();
        changed[twin].entry = bodies[index("main")].entry;
        refused(&changed, ids.clone(), true);
        changed[twin] = bodies[twin].clone();
        changed[twin].mir.ret_hi_ty = Some(MirTy::I64);
        refused(&changed, ids.clone(), true);
        changed[twin] = bodies[twin].clone();
        changed[twin].mir.opaque_words = true;
        refused(&changed, ids.clone(), true);
        changed[twin] = bodies[twin].clone();
        let main = index("main");
        changed[main].mir.pair_twin = Some(label);
        refused(&changed, ids.clone(), true);
        changed[main] = bodies[main].clone();
        let f = &mut changed[main].mir;
        let hi = f.blocks.iter().flat_map(|b| &b.insts).find_map(|inst| match inst {
            MirInst::Call { target, dest_hi, .. } if *target == label => *dest_hi,
            _ => None,
        }).unwrap();
        f.types[hi.index()] = MirTy::MaybeObj;
        refused(&changed, ids, true);
    }

    fn module(memory: &[u8], data_count: Option<u32>) -> Vec<u8> {
        let mut m = WASM_MAGIC.to_vec();
        write_section(&mut m, SECTION_MEMORY, memory);
        if let Some(n) = data_count {
            write_section(&mut m, SECTION_DATA_COUNT, &[n as u8]);
        }
        let mut slot = slot_magic().to_vec();
        slot.extend_from_slice(&SLOT_EMPTY);
        let mut data = vec![1, 0, 0x41, 0x80, 0x08, 0x0b, slot.len() as u8];
        data.extend_from_slice(&slot);
        write_section(&mut m, SECTION_DATA, &data);
        m
    }

    #[test]
    fn package_goes_past_the_initial_memory_and_into_the_slot() {
        let runner = module(&[1, 0, 17], Some(1));
        assert!(is_wasm_runner(&runner));
        let package = vec![7u8; 70000];
        let out = embed_package(&runner, &package, &[], &[]).unwrap();
        assert!(!is_wasm_runner(&out));
        let sections = read_sections(&out).unwrap();
        let mem = sections.iter().find(|s| s.id == SECTION_MEMORY).unwrap();
        let limits = read_memory(&out[mem.body.clone()]).unwrap();
        assert_eq!((limits.min, limits.max), (19, None));
        let count = sections.iter().find(|s| s.id == SECTION_DATA_COUNT).unwrap();
        assert_eq!(&out[count.body.clone()], &[2]);
        let magic = slot_magic();
        let i = out.windows(16).position(|w| w == magic).unwrap() + 16;
        assert_eq!(u32::from_le_bytes(out[i..i + 4].try_into().unwrap()), 17 * 65536);
        assert_eq!(u32::from_le_bytes(out[i + 4..i + 8].try_into().unwrap()), 70000);
        assert!(out.ends_with(&package));
        // A packaged module is not a runner.
        assert!(embed_package(&out, &package, &[], &[]).is_err());
    }

    /// A runner with threads, as rustc writes one for wasm32-wasip1-threads:
    /// a shared memory it imports, `wasi.thread-spawn`, and a start function
    /// that copies its passive data in.
    fn threads_module() -> Vec<u8> {
        let mut m = WASM_MAGIC.to_vec();
        // Type 0: () -> (); type 1: (i32) -> i32.
        write_section(&mut m, SECTION_TYPE, &[2, 0x60, 0, 0, 0x60, 1, 0x7f, 1, 0x7f]);
        let mut imports = vec![2];
        for (module, name) in [("wasi", "thread-spawn"), ("env", "memory")] {
            imports.push(module.len() as u8);
            imports.extend_from_slice(module.as_bytes());
            imports.push(name.len() as u8);
            imports.extend_from_slice(name.as_bytes());
            if name == "memory" {
                // Shared, min 17, max 100.
                imports.extend_from_slice(&[2, 3, 17, 100]);
            } else {
                imports.extend_from_slice(&[0, 1]);
            }
        }
        write_section(&mut m, SECTION_IMPORT, &imports);
        write_section(&mut m, SECTION_FUNCTION, &[1, 0]);
        write_section(&mut m, SECTION_START, &[1]);
        write_section(&mut m, SECTION_DATA_COUNT, &[1]);
        write_section(&mut m, SECTION_CODE, &[1, 2, 0, 0x0b]);
        let mut slot = slot_magic().to_vec();
        slot.extend_from_slice(&SLOT_EMPTY);
        let mut data = vec![1, 1, slot.len() as u8];
        data.extend_from_slice(&slot);
        write_section(&mut m, SECTION_DATA, &data);
        m
    }

    #[test]
    fn a_shared_memory_gets_the_package_once_from_a_new_start_function() {
        let runner = threads_module();
        assert!(read_runner_bytes(&runner, THREADS));
        assert!(!read_runner_bytes(&runner, TRIPLE));
        let package = vec![7u8; 100];
        let out = embed_package(&runner, &package, &[], &[]).unwrap();
        let sections = read_sections(&out).unwrap();
        let body = |id: u8| &out[sections.iter().find(|s| s.id == id).unwrap().body.clone()];
        // The memory grew one page, stays shared, keeps its cap.
        let imports = read_imports(body(SECTION_IMPORT)).unwrap();
        let memory = imports.memory.unwrap().limits;
        assert_eq!((memory.min, memory.max, memory.shared, imports.functions), (18, Some(100), true, 1));
        // A () -> () type and a function of it, which the start section names.
        assert!(body(SECTION_TYPE).ends_with(&[0x60, 0, 0]));
        assert_eq!(body(SECTION_TYPE)[0], 3);
        assert_eq!(body(SECTION_FUNCTION), &[2, 0, 2]);
        assert_eq!(body(SECTION_START), &[2]);
        assert_eq!(body(SECTION_DATA_COUNT), &[2]);
        // It copies segment 1 (the package) to 17 pages once, guarded by the
        // last word of the new page, then calls the runner's start (fn 1).
        let code = body(SECTION_CODE);
        assert_eq!(code[0], 2);
        let f = init_memory(18 * 65536 - 4, 17 * 65536, 100, 1, Some(1));
        assert!(code.ends_with(&f));
        // The package is a passive segment.
        let data = body(SECTION_DATA);
        let mut tail = vec![1];
        leb_u32(&mut tail, 100);
        tail.extend_from_slice(&package);
        assert!(data.ends_with(&tail));
        let magic = slot_magic();
        let i = out.windows(16).position(|w| w == magic).unwrap() + 16;
        assert_eq!(u32::from_le_bytes(out[i..i + 4].try_into().unwrap()), 17 * 65536);
    }

    #[test]
    fn a_threaded_script_makes_the_memory_the_package_needs() {
        let runner = threads_module();
        let out = embed_package(&runner, &[7u8; 100], &[], &[]).unwrap();
        assert!(shares_memory(&out));
        let script = "a();wasmMemory=new WebAssembly.Memory({initial:12,maximum:32768,shared:true});b()";
        let fitted = fit_script_memory(script, &out).unwrap();
        assert_eq!(fitted, "a();wasmMemory=new WebAssembly.Memory({initial:18,maximum:32768,shared:true});b()");
        // A larger linked size stays; a module that defines its memory leaves
        // the script alone.
        let big = script.replace("initial:12", "initial:300");
        assert_eq!(fit_script_memory(&big, &out).unwrap(), big);
        let plain = embed_package(&module(&[1, 0, 17], Some(1)), &[7u8; 100], &[], &[]).unwrap();
        assert!(!shares_memory(&plain));
        assert_eq!(fit_script_memory(script, &plain).unwrap(), script);
        assert!(fit_script_memory("no memory here", &out).is_err());
    }

    fn read_runner_bytes(runner: &[u8], triple: &str) -> bool {
        let dir = tempfile_dir();
        let path = dir.join("runner.wasm");
        std::fs::write(&path, runner).unwrap();
        let ok = read_runner(triple, &path).is_ok();
        let _ = std::fs::remove_dir_all(&dir);
        ok
    }

    fn tempfile_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("coil-threads-runner-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_code_table_goes_first_and_into_its_slot() {
        let mut runner = module(&[1, 0, 17], Some(1));
        // The runner's code slot, as `coil-embed` has it (in a custom
        // section here: only its bytes matter).
        let code_magic = forwards(CODE_SLOT_MAGIC_REVERSED);
        let mut custom = vec![1, b'c'];
        custom.extend_from_slice(&code_magic);
        custom.extend_from_slice(&SLOT_EMPTY);
        write_section(&mut runner, 0, &custom);
        let package = vec![7u8; 100];
        let code = vec![9u8; 20];
        let out = embed_package(&runner, &package, &code, &[]).unwrap();
        let slot = |magic: &[u8; 16]| {
            let i = out.windows(16).position(|w| w == magic).unwrap() + 16;
            (u32::from_le_bytes(out[i..i + 4].try_into().unwrap()), u32::from_le_bytes(out[i + 4..i + 8].try_into().unwrap()))
        };
        assert_eq!(slot(&code_magic), (17 * 65536, 20));
        assert_eq!(slot(&slot_magic()), (17 * 65536 + 32, 100));
        let data = read_sections(&out).unwrap().into_iter().find(|s| s.id == SECTION_DATA).unwrap();
        assert!(out[data.body].ends_with(&package));
    }

    #[test]
    fn a_memory_cap_too_small_is_refused() {
        let runner = module(&[1, 1, 17, 18], None);
        assert!(embed_package(&runner, &[0; 10], &[], &[]).is_ok());
        assert!(embed_package(&runner, &vec![0; 70000], &[], &[]).unwrap_err().contains("capped"));
    }

    #[test]
    fn signed_leb_round_trips_large_addresses() {
        let mut out = Vec::new();
        leb_i32(&mut out, 17 * 65536);
        assert_eq!(out, [0x80, 0x80, 0xc4, 0x00]);
        out.clear();
        leb_i32(&mut out, 0x8000_0000u32 as i32);
        assert_eq!(out, [0x80, 0x80, 0x80, 0x80, 0x78]);
    }
}

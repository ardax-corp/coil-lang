//! An independent final link. Runtime kits contain a Rust runtime and
//! link inputs, not the SDK headers needed for this ABI adapter.
use super::*;
use compiler::native_mir::NativeBody;

pub(super) fn package(
    pipeline: &Pipeline,
    program: &ArchivedProgram,
    bodies: Vec<NativeBody>,
    link: &LinkInputs,
    output: &str,
) -> Result<(), String> {
    let target = link.target;
    let platform = match target.triple {
        "x86_64-unknown-linux-gnu" => "-DRF_GNU",
        "x86_64-apple-darwin" => "-DRF_INTEL",
        "aarch64-apple-darwin" => "-DRF_ARM",
        "x86_64-pc-windows-gnu" => "-DRF_WIN",
        _ => return Err(format!("unsupported target {target}")),
    };
    let debug = pipeline.program_debug_full();
    let named = |id, name: &str| {
        debug
            .fn_symbols
            .iter()
            .any(|s| s.body_id == id && s.name == name)
    };
    // No dynamic setup, or exactly one libc binding plus two slots
    // per declaration. Never skip a user initializer.
    let symbols = pipeline.extern_symbols();
    let imports: Vec<_> = symbols.iter().map(|(_, s)| s.as_str()).collect();
    let setup = if imports.is_empty() {
        program.static_slot_count == 0 && program.startup.is_empty()
    } else {
        pipeline.host_grants().allow_libc
            && symbols
                .iter()
                .all(|(lib, s)| lib == "c" && matches!(s.as_str(), "getchar" | "putchar"))
            && program.static_slot_count as usize == 1 + 2 * imports.len()
            && matches!(program.startup.as_slice(),[common::StartupOp::Call{entry}] if named(*entry,"__module_setup"))
    };
    if !setup || !program.exports.is_empty() || !program.main.is_some_and(|id| named(id, "main")) {
        return Err(
            "requires main, no additional startup, and at most getchar/putchar with --allow-libc"
                .into(),
        );
    }
    let mut mains = bodies.iter().filter(|b| b.name == "main");
    let main = mains.next().ok_or("missing main")?;
    if mains.next().is_some() || !main.mir.params.is_empty() {
        return Err("expected one argument-free main".into());
    }
    let (object, count, literals) = coil_native::runtime_free::object(
        target.triple,
        main.mir.clone(),
        &bodies,
        &imports,
        &program.strings,
    )?;
    // Emit only compiler-owned names, in the same order as the object.
    let mut adapter = include_str!("runtime_free.c").to_owned();
    if !literals.is_empty() {
        adapter.push_str("int64_t rf_literal(int64_t i) { static const char *const pool[] = {");
        for literal in &literals {
            adapter.push('"');
            for byte in literal.bytes() {
                adapter.push_str(&format!("\\{byte:03o}"));
            }
            adapter.push_str("\",");
        }
        adapter.push_str("}; return (intptr_t)pool[i]; }\n");
    }
    let mut table = String::new();
    for i in 0..count {
        adapter.push_str(&format!(
            "extern int64_t coil_bootstrap_rf_worker_{i}(int64_t);\n"
        ));
        table.push_str(&format!("coil_bootstrap_rf_worker_{i},"));
    }
    adapter.push_str(&format!("static Worker worker_at(int64_t i) {{ static const Worker workers[] = {{{table}}}; return workers[i]; }}\n"));
    let key = format!("CC_{}", target.triple.replace('-', "_"));
    let cc = std::env::var_os(&key)
        .or_else(|| {
            target
                .is_host()
                .then(|| std::env::var_os("CC").unwrap_or_else(|| "cc".into()))
        })
        .ok_or_else(|| format!("set {key} to a C driver configured with the target SDK"))?;
    let dir = link_dir()?;
    let result = (|| {
        let exe = dir.join("app.exe");
        let mut cmd = std::process::Command::new(cc);
        let src = dir.join("adapter.c");
        let obj = dir.join("program.o");
        fs::write(&src, adapter).map_err(|e| e.to_string())?;
        fs::write(&obj, object).map_err(|e| e.to_string())?;
        cmd.args(["-std=c11", "-O2", platform]);
        if !literals.is_empty() {
            cmd.arg("-DRF_TEXT");
            if platform == "-DRF_WIN" {
                cmd.arg("-municode");
            }
        }
        if matches!(link.strip, StripSymbols::All) {
            cmd.arg(if target.os == crate::target::Os::Macos {
                "-Wl,-x"
            } else {
                "-s"
            });
        }
        if target.os == crate::target::Os::Linux {
            cmd.arg("-pthread");
        }
        let link = cmd
            .arg(src)
            .arg(obj)
            .arg("-o")
            .arg(&exe)
            .output()
            .map_err(|e| format!("{cmd:?}: {e}"))?;
        if !link.status.success() {
            return Err(format!(
                "{cmd:?}: {}",
                String::from_utf8_lossy(&link.stderr)
            ));
        }
        fs::copy(exe, output).map_err(|e| e.to_string())?;
        make_executable(Path::new(output));
        Ok(())
    })();
    let _ = fs::remove_dir_all(dir);
    result
}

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
    // A library occupies one slot plus two per declaration. Accept
    // exactly that setup, with no other initializers or snapshots.
    if !pipeline.host_grants().allow_libc
        || pipeline.extern_symbols()
            != [
                ("c".into(), "getchar".into()),
                ("c".into(), "putchar".into()),
            ]
        || program.static_slot_count != 5
        || !program.exports.is_empty()
        || !matches!(program.startup.as_slice(),[common::StartupOp::Call{entry}] if named(*entry,"__module_setup"))
        || !program.main.is_some_and(|id| named(id, "main"))
    {
        return Err("requires main and only extern \"c\" getchar, putchar (in order) with --allow-libc and no additional startup".into());
    }
    let mut mains = bodies.iter().filter(|b| b.name == "main");
    let main = mains.next().ok_or("missing main")?;
    if mains.next().is_some() || !main.mir.params.is_empty() {
        return Err("expected one argument-free main".into());
    }
    let object = coil_native::runtime_free::object(target.triple, main.mir.clone(), &bodies)?;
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
        fs::write(&src, include_str!("runtime_free.c")).map_err(|e| e.to_string())?;
        fs::write(&obj, object).map_err(|e| e.to_string())?;
        cmd.args(["-std=c11", "-O2", platform]);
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

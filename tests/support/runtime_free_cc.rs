// Test-only CC driver. Redirect only the provider imports of the generated
// object. The SDK's own allocator and the normal executable stay untouched.
use std::{env, path::Path, process::Command};

fn main() {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let obj = args
        .iter()
        .map(Path::new)
        .find(|p| p.ends_with("program.o"))
        .unwrap();
    let mut copy = Command::new(env::var_os("RF_OBJCOPY").unwrap());
    let prefix = if cfg!(target_os = "macos") { "_" } else { "" };
    let alloc = if cfg!(windows) { "HeapAlloc" } else { "malloc" };
    let free = if cfg!(windows) { "HeapFree" } else { "free" };
    for name in [alloc, free] {
        copy.arg("--redefine-sym")
            .arg(format!("{prefix}{name}={prefix}test_{name}"));
    }
    if cfg!(target_os = "linux") && env::var_os("RF_BLOCK_PROBE").is_some() {
        copy.args(["--redefine-sym", "calloc=test_calloc"]);
    }
    assert!(copy.arg(obj).status().unwrap().success());
    let status = Command::new(env::var_os("CC").unwrap_or_else(|| "cc".into()))
        .arg("-include")
        .arg(env::var_os("RF_HEADER").unwrap())
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
}

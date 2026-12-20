// Test-only CC driver. Capture exactly what was linked before coil cleans
// the temporary link directory. The strict executable never links this tool.
use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let dir = PathBuf::from(env::var_os("LINK_REPORT").unwrap());
    let mut cc = Command::new(env::var_os("CC").unwrap_or_else(|| "cc".into()));
    let args: Vec<_> = env::args().skip(1).collect();
    let output = &args[args.iter().position(|arg| arg == "-o").unwrap() + 1];
    cc.args(&args);
    cc.arg("-Xlinker")
        .arg(if cfg!(target_os = "macos") {
            "-map"
        } else {
            "-Map"
        })
        .arg("-Xlinker")
        .arg(dir.join("link.map"));
    fs::write(
        dir.join("link.argv"),
        cc.get_args()
            .map(|s| s.to_str().unwrap())
            .collect::<Vec<_>>()
            .join("\0"),
    )
    .unwrap();
    assert!(cc.status().unwrap().success());
    fs::copy(output, dir.join("linked.bin")).unwrap();
}

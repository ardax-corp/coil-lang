//! A `readonly class`'s `invariant` is checked after every `new C(…)`, in
//! any module and at every optimization level, unless contracts are off:
//! the optimizer reads it as a fact about every instance's fields
//! (docs/internals/contracts.md, "Facts"). Before, a `new` in another
//! module skipped the check, as did `-O2`.

use std::path::Path;
use std::process::Command;

const CLASS: &str = "readonly class Span
    invariant self.len >= 0, \"negative length\"
    invariant self.start >= 0 && self.start <= 1000
{
    start: int,
    len: int,
}

impl Span {
    pub fn len() -> int {
        return self.len;
    }
}
";

const MAIN: &str = "use span::Span;
use io::sync::println;
use string::format;

fn main() {
    let ok = new Span(3, 4);
    let _ = println(format(\"%i\", ok.len()));
    let bad = new Span(3, -1);
    let _ = println(format(\"%i\", bad.len()));
}
";

fn run(bin: &str, dir: &Path, mode: &[&str]) -> (bool, String, String) {
    let mut cmd = Command::new(bin);
    cmd.args(mode);
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    let out = cmd.arg("--root").arg(dir).arg(dir.join("main.coil")).output().expect("coil run");
    (out.status.success(), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
}

#[test]
fn a_readonly_invariant_is_checked_after_a_new_in_another_module() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let dir = std::env::temp_dir().join(format!("coil_readonly_invariant_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("span.coil"), CLASS).unwrap();
    std::fs::write(dir.join("main.coil"), MAIN).unwrap();

    let mut wrong = Vec::new();
    for mode in [&[][..], &["-O", "0"][..], &["-O", "2"][..], &["--engine", "wasm"][..], &["--contracts", "requires"][..]] {
        let (ok, stdout, stderr) = run(&bin, &dir, mode);
        let want = "contract violated: invariant self.len >= 0 (\"negative length\") in new Span";
        if ok || stdout != "4\n" || !stderr.contains(want) {
            wrong.push(format!("{mode:?}: ok={ok} stdout={stdout:?} stderr={}", stderr.lines().next().unwrap_or("")));
        }
    }
    // Contracts off: no check, and no fact either.
    let (ok, stdout, _) = run(&bin, &dir, &["--contracts", "off"]);
    if !ok || stdout != "4\n-1\n" {
        wrong.push(format!("off: ok={ok} stdout={stdout:?}"));
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

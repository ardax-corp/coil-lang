//! `coil completions SHELL [--spec FILE]`: scripts for coil itself (with the
//! flags of the helpers it forwards to) and for a tool's spec.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

fn coil_bin() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)"))
}

fn coil(args: &[&str], stdin: Option<&str>) -> Output {
    let mut child = Command::new(coil_bin())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn coil");
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(stdin.unwrap_or("").as_bytes()).unwrap();
    drop(pipe);
    child.wait_with_output().expect("coil output")
}

fn stdout(out: &Output) -> String {
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout.clone()).unwrap()
}

#[test]
fn every_shell_gets_coils_commands_and_flags() {
    for shell in ["bash", "zsh", "fish", "powershell", "pwsh", "elvish", "nushell", "nu", "clink", "cmd"] {
        let script = stdout(&coil(&["completions", shell], None));
        for word in ["compile", "package", "completions", "opt-level"] {
            assert!(script.contains(word), "{shell} script has no `{word}`");
        }
    }
}

#[test]
fn forwarded_commands_complete_the_helpers_flags() {
    let helper = coil_bin().with_file_name(format!("coil-test{}", std::env::consts::EXE_SUFFIX));
    if !helper.is_file() {
        return; // `cargo test -p coil` alone does not build coil-test
    }
    let script = stdout(&coil(&["completions", "fish"], None));
    assert!(script.contains("__fish_coil_using_subcommand test\" -l fail-fast"), "{script}");
    assert!(script.contains("__fish_coil_using_subcommand mutate\" -l min-score"), "{script}");
}

#[test]
fn a_spec_on_stdin_completes_another_program() {
    let spec = "cmd\tspool\tCoil project manager\n\
                cmd\tbuild\tPackage the project\n\
                flag\tbuild\tjit\t\t\t\tPackage the JIT runner\n\
                flag\tbuild\topt-level\tO\tLEVEL\tvalues:0,1,2,3\tOptimization\n\
                cmd\tdebug\tDebugger\n\
                like\tdebug\tdebug\n";
    let script = stdout(&coil(&["completions", "bash", "--spec", "-"], Some(spec)));
    assert!(script.contains("_spool()"), "{script}");
    assert!(script.contains("complete -F _spool"), "{script}");
    assert!(script.contains("--jit"), "{script}");
    // `like debug debug` copies coil debug's flags.
    assert!(script.contains("--dap"), "{script}");
    assert!(!script.contains("_coil()"), "{script}");
}

#[test]
fn a_bad_spec_names_its_line() {
    let out = coil(&["completions", "zsh", "--spec", "-"], Some("cmd\ttool\t\nflag\tnope\tx\t\t\t\t\n"));
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("spec line 2"), "{err}");
}

#[test]
fn an_unknown_shell_is_refused() {
    let out = coil(&["completions", "tcsh"], None);
    assert!(!out.status.success());
}

//! `coil completions SHELL [--spec FILE]`: a shell completion script for
//! coil, or for a tool (spool) that describes its command line in a spec.

use std::io::Read;

use clap::Command;
use coil_args::completion::{Shell, read_spec, render, replace_args};

/// `coil`'s command line with the flags of the commands it forwards to a
/// helper (`coil test` → `coil-test`) filled in from that helper, when it is
/// there to ask.
pub(crate) fn coil_command() -> Command {
    let mut cmd = crate::cli::raw_command();
    for (sub, helper, leading) in [
        ("test", "test", &[][..]),
        ("mutate", "test", &["mutate"][..]),
        ("verify", "verify", &[][..]),
        ("lsp", "lsp", &[][..]),
        ("doc", "doc", &[][..]),
    ] {
        if let Some(spec) = helper_spec(helper, leading)
            && let Ok(helper_cmd) = read_spec(&spec, None)
        {
            cmd = replace_args(cmd, sub, &helper_cmd);
        }
    }
    cmd
}

#[cfg(not(target_family = "wasm"))]
fn helper_spec(helper: &str, leading: &[&str]) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let name = format!("coil-{helper}");
    // `lsp`, `doc` and `verify` are spool's; the rest are built with coil.
    let path = if matches!(helper, "lsp" | "doc" | "verify") {
        coil_cli::installed_tool(&name)?
    } else {
        coil_cli::sibling_bin(&exe, &name)
    };
    if !path.is_file() {
        return None;
    }
    let mut command = std::process::Command::new(&path);
    command.args(leading).arg(coil_args::completion::SPEC_FLAG).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    coil_build_id::mark_helper(&mut command, &exe);
    let out = command.output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

#[cfg(target_family = "wasm")]
fn helper_spec(_helper: &str, _leading: &[&str]) -> Option<String> {
    None
}

/// Prints the script; returns the exit code.
pub(crate) fn cmd_completions(shell: Shell, spec: Option<&str>) -> i32 {
    let coil = coil_command();
    let Some(file) = spec else {
        print!("{}", render(shell, coil, "coil"));
        return 0;
    };
    let text = if file == "-" {
        let mut s = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut s) {
            eprintln!("coil completions: cannot read the spec from stdin: {e}");
            return 1;
        }
        s
    } else {
        match std::fs::read_to_string(file) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("coil completions: cannot read {file}: {e}");
                return 1;
            }
        }
    };
    match read_spec(&text, Some(&coil)) {
        Ok(cmd) => {
            let name = cmd.get_name().to_string();
            print!("{}", render(shell, cmd, &name));
            0
        }
        Err(e) => {
            eprintln!("coil completions: {file}: {e}");
            1
        }
    }
}

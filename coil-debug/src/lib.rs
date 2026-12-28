//! `coil-debug` — GDB-style REPL and DAP debug adapter.

mod capture;
mod control;
mod dap;
mod debugger;
mod render;
mod repl;
mod session;

use std::process::exit;

pub use repl::{DebugArgs, cmd_debug};

pub fn cmd_dap(extra_roots: Vec<std::path::PathBuf>, grants: compiler::HostGrants) {
    if let Err(e) = dap::run_dap_server(extra_roots, grants) {
        eprintln!("coil-debug: DAP error: {e}");
        exit(1);
    }
}

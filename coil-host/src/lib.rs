//! What runs a compiled [`Pipeline`], shared by `coil`, `coil test` and
//! `coil debug`: the native engine's inputs ([`native`]) and the WebAssembly
//! engine ([`engine`]).

pub mod engine;
#[cfg(not(target_family = "wasm"))]
pub mod native;

use std::path::PathBuf;

use compiler::Pipeline;
use coil_cli::libraries::DloadGate;

/// Fail-closed dload integrity for binaries that run a compiled Pipeline .
///
/// Compile-time `--allow-dload` is not re-applied. Pins, trusted, and host
/// extra grants remain locators / integrity.
pub fn pipeline_dload_gate(pipeline: &Pipeline) -> DloadGate {
    let pins = pipeline.dload_native_pins();
    let trusted = pipeline.dload_trusted_stems();
    let mut gate = DloadGate::from_consumer_trusted(&pins, &trusted);
    for stem in pipeline.extra_dload_stems() {
        gate.grant_stem(stem);
    }
    for (stem, path) in pipeline.extra_dload_grants() {
        let _ = gate.grant_file(stem, path);
    }
    gate
}

/// Bind the default `src` root under cwd plus any extra `--root` directories.
pub fn bind_cli_roots(pipeline: &mut Pipeline, extra: Vec<PathBuf>) {
    let dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    pipeline.bind_project_roots_with_default(dir, extra);
}

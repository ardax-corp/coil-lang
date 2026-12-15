//! Runtime checks for packaged / embedded programs.

use std::path::Path;

use super::gate::DloadGate;
use super::resolve::resolve_library;

/// Verify that each named library can be resolved (for `coil package --check-native`).
pub fn check_native_libraries(
    names: &[String],
    base_dir: Option<&Path>,
    gate: &DloadGate,
) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    let mut errors = Vec::new();
    for name in names {
        match resolve_library(name, base_dir, &[], gate) {
            Ok(_) => {}
            Err(e) => errors.push(format!("  - {name}: {e}")),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "packaging check failed: shared libraries required by this program are missing:\n{}\n\
             hint: install the libraries or place them next to the packaged executable",
            errors.join("\n")
        ))
    }
}

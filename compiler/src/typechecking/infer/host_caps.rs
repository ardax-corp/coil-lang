//! Compile-time host capability gates for FFI (`dload`, process-exec
//! symbols), checked where they are declared. The host calls (`env::exit`,
//! `open`, …) are checked over what the program reaches, after codegen
//! (`Compiler::capability_violations`).

use std::ops::Range;

use reporting::ErrorCode;

use crate::typechecking::Checker;

impl Checker {
    /// Apply CLI / Pipeline grants for this typecheck (deny-all by default).
    pub(crate) fn set_host_grants(
        &mut self,
        grants: crate::HostGrants,
        extra_dload_stems: Vec<String>,
    ) {
        self.host_grants = grants;
        self.dload_host_stems = extra_dload_stems;
    }

    /// This typecheck's grants.
    pub(crate) fn host_grants(&self) -> &crate::HostGrants {
        &self.host_grants
    }

    pub(super) fn gate_ffi_exec_symbol(
        &mut self,
        symbol: &str,
        bind_name: &str,
        range: Range<usize>,
    ) {
        // The runtime written in Coil is no program's code: what starts a
        // process there is the granted `process::Command`.
        if !common::is_ffi_exec_symbol(symbol) || self.current_module() == crate::macros::RT_MODULE {
            return;
        }
        self.ffi_exec_names.insert(bind_name.to_string());
        if self.host_grants.allow_ffi_exec {
            return;
        }
        let _ = self.error_with_help(
            ErrorCode::HostFfiExecDenied,
            format!("FFI process-exec `{symbol}` requires `--allow-ffi-exec`"),
            range,
            Some("pass `--allow-ffi-exec` (or `Pipeline::grant_ffi_exec`)".to_string()),
        );
    }

    pub(super) fn gate_ffi_exec_call(&mut self, ident: &str, range: Range<usize>) {
        if self.host_grants.allow_ffi_exec
            || !self.ffi_exec_names.contains(ident)
            || self.current_module() == crate::macros::RT_MODULE
        {
            return;
        }
        let _ = self.error_with_help(
            ErrorCode::HostFfiExecDenied,
            format!("call to FFI process-exec `{ident}` requires `--allow-ffi-exec`"),
            range,
            Some("pass `--allow-ffi-exec` (or `Pipeline::grant_ffi_exec`)".to_string()),
        );
    }

    /// An `extern` block's library: `extern "c"` (and the other libc
    /// aliases) and the system libraries of [`common::SystemLibrary`]
    /// (`CoreServices`, `kernel32`, …) need `--allow-libc`; any other
    /// library the `dload` grant.
    pub(super) fn gate_extern_library(&mut self, raw: &str, range: Range<usize>) {
        if !common::is_system_library(raw) {
            self.gate_dload_stem(raw, range);
            return;
        }
        // The runtime written in Coil is no program's code.
        if self.host_grants.allow_libc || self.current_module() == crate::macros::RT_MODULE {
            return;
        }
        let what = if common::is_libc_alias(raw) || common::is_libc_alias(&common::dload_request_stem(raw)) {
            "the C library"
        } else {
            "a system library"
        };
        let _ = self.error_with_help(
            ErrorCode::HostDloadDenied,
            format!("`extern \"{raw}\"` ({what}) requires `--allow-libc`"),
            range,
            Some(
                "C and system library functions reach past every other grant: pass `--allow-libc` \
                 (spool: `libc = true` under `[permissions]`) only for code you trust"
                    .to_string(),
            ),
        );
    }

    /// A reference to `mem::raw`: code in this module must hold
    /// `--allow-memory` (for every module, or for this one).
    pub(super) fn gate_raw_memory(&mut self, range: Range<usize>) {
        let module = self.current_module().to_string();
        // The compiler's own hooks (step 3a) are no program's code.
        if module == crate::macros::MEM_RC_MODULE
            || module == crate::macros::MEM_ARENA_MODULE
            || module == crate::macros::MEM_GC_MODULE
            || module == crate::macros::MEM_REGION_MODULE
            || module == crate::macros::MEM_SLAB_MODULE
            || module == crate::macros::RT_MODULE
            || self.host_grants.allows_memory(&module)
        {
            return;
        }
        let shown = if module.is_empty() { "the entry module".to_string() } else { format!("module `{module}`") };
        let _ = self.error_with_help(
            ErrorCode::HostCapDenied,
            format!("raw memory (`mem::raw`) in {shown} requires `--allow-memory`"),
            range,
            Some(
                "raw loads and stores reach past every other grant: pass `--allow-memory` \
                 (or `--allow-memory=MODULE` for one module) only for code you trust"
                    .to_string(),
            ),
        );
    }

    fn gate_dload_stem(&mut self, raw: &str, range: Range<usize>) {
        let stem = common::dload_request_stem(raw);
        if self.dload_stem_granted(&stem) {
            return;
        }
        let _ = self.error_with_help(
            ErrorCode::HostDloadDenied,
            format!("`dload` of `{stem}` requires `--allow-dload {stem}`"),
            range,
            Some("pass `--allow-dload STEM` (a run also needs `--dload-pin` or `--dload-trusted`)".to_string()),
        );
    }

    fn dload_stem_granted(&self, stem: &str) -> bool {
        if self.host_grants.allows_dload_stem(stem) {
            return true;
        }
        self.dload_host_stems
            .iter()
            .any(|s| !common::is_system_library(s) && common::dload_request_stem(s) == stem)
    }
}

#[cfg(test)]
mod tests {
    use crate::typechecking::Checker;
    use parser::Pratt;
    use reporting::ErrorCode;

    fn check_codes(src: &str, grants: crate::HostGrants, extra: &[&str]) -> Vec<ErrorCode> {
        let ast = Pratt::default().parse(src).expect("parse");
        let mut c = Checker::new();
        c.set_host_grants(grants, extra.iter().map(|s| (*s).to_string()).collect());
        let _ = c.check_program(&ast);
        c.take_messages()
            .into_iter()
            .filter_map(|m| m.code())
            .collect()
    }

    #[test]
    fn extern_ungranted_stem_is_error() {
        let src = r#"
extern "notalist" {
    fn f() -> int;
}
fn main() { let _ = f(); }
"#;
        let codes = check_codes(src, crate::HostGrants::deny_all(), &[]);
        assert!(codes.contains(&ErrorCode::HostDloadDenied), "{codes:?}");
    }

    #[test]
    fn extern_granted_stem_typechecks() {
        let src = r#"
extern "plugin" {
    fn f() -> int;
}
fn main() { let _ = f(); }
"#;
        let mut g = crate::HostGrants::deny_all();
        g.grant_dload_allow("plugin");
        let codes = check_codes(src, g, &[]);
        assert!(!codes.contains(&ErrorCode::HostDloadDenied), "{codes:?}");
    }

    #[test]
    fn extern_libc_denied_even_when_flagged() {
        let src = r#"
extern "c" {
    fn abs(int x) -> int;
}
fn main() { let _ = abs(1); }
"#;
        let mut g = crate::HostGrants::deny_all();
        g.grant_dload_allow("c");
        let codes = check_codes(src, g, &["c"]);
        assert!(codes.contains(&ErrorCode::HostDloadDenied), "{codes:?}");
    }

    /// A system framework or DLL takes `--allow-libc`, on any system (the
    /// library is bound when the program loads it), never `--allow-dload`.
    #[test]
    fn extern_system_libraries_take_allow_libc() {
        for lib in ["kernel32", "Kernel32.dll", "CoreServices", "CoreFoundation.framework"] {
            let src = format!("extern \"{lib}\" {{\n    fn f() -> int;\n}}\nfn main() {{ let _ = f(); }}\n");
            let mut g = crate::HostGrants::deny_all();
            g.grant_dload_allow(lib);
            let codes = check_codes(&src, g, &[lib]);
            assert!(codes.contains(&ErrorCode::HostDloadDenied), "{lib}: {codes:?}");
            let mut g = crate::HostGrants::deny_all();
            g.allow_libc = true;
            let codes = check_codes(&src, g, &[]);
            assert!(!codes.contains(&ErrorCode::HostDloadDenied), "{lib}: {codes:?}");
        }
    }

    #[test]
    fn extern_execve_call_without_ffi_exec_is_error() {
        let src = r#"
extern "plugin" {
    fn execve(ptr path, ptr argv, ptr envp) -> int;
}
fn main() { let _ = execve(0 as ptr, 0 as ptr, 0 as ptr); }
"#;
        let mut g = crate::HostGrants::deny_all();
        g.grant_dload_allow("plugin");
        let codes = check_codes(src, g, &[]);
        assert!(codes.contains(&ErrorCode::HostFfiExecDenied), "{codes:?}");
    }

    #[test]
    fn extern_system_call_with_ffi_exec_typechecks() {
        let src = r#"
extern "plugin" {
    fn system() -> int;
}
fn main() { let _ = system(); }
"#;
        let mut g = crate::HostGrants::deny_all();
        g.grant_dload_allow("plugin");
        g.allow_ffi_exec = true;
        let codes = check_codes(src, g, &[]);
        assert!(!codes.contains(&ErrorCode::HostFfiExecDenied), "{codes:?}");
    }

    #[test]
    fn extern_system_call_without_ffi_exec_is_error() {
        let src = r#"
extern "plugin" {
    fn system() -> int;
}
fn main() { let _ = system(); }
"#;
        let mut g = crate::HostGrants::deny_all();
        g.grant_dload_allow("plugin");
        let codes = check_codes(src, g, &[]);
        assert!(codes.contains(&ErrorCode::HostFfiExecDenied), "{codes:?}");
        assert!(!codes.contains(&ErrorCode::HostDloadDenied), "{codes:?}");
    }

    #[test]
    fn extra_host_stem_allows_extern_block() {
        let src = r#"
extern "plugin" {
    fn f() -> int;
}
fn main() { let _ = f(); }
"#;
        let codes = check_codes(src, crate::HostGrants::deny_all(), &["plugin"]);
        assert!(!codes.contains(&ErrorCode::HostDloadDenied), "{codes:?}");
    }
}

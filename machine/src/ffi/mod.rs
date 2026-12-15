//! FFI: explicit signatures and libffi dispatch (no runtime guessing).

#[cfg(not(target_family = "wasm"))]
mod call;
#[cfg(not(target_family = "wasm"))]
mod closure;
mod direct;
mod error;
mod gate;
#[cfg(target_family = "wasm")]
mod nolib;
mod read;
mod registry;
mod resolve;
mod runtime;
mod signature;
mod static_libs;
#[cfg(not(target_family = "wasm"))]
mod stub;

#[cfg(not(target_family = "wasm"))]
pub use call::{
    InvokeContext, Lends, PreparedCall, invoke_via_libffi, pack_struct_into, pack_struct_lending, prepare_cif, prepare_cif_for_symbol,
    prepare_variadic_cif, promote_variadic_arg_type, resolve_symbol, strings_arg, unpack_struct_any, unpack_struct_from, unpack_struct_into,
};
pub use direct::{DirectCopies, DirectPtr, SizedInts, StructArray, StructBack, store_struct_element, struct_array_elements};
#[cfg(not(target_family = "wasm"))]
pub use closure::{OwnedClosure, ProgramCallFn, make_callback};
#[cfg(target_family = "wasm")]
pub use nolib::{
    InvokeContext, Lends, Library, OwnedClosure, PreparedCall, ProgramCallFn,
    invoke_via_libffi, make_callback, pack_struct_into, pack_struct_lending, unpack_struct_any, prepare_cif, prepare_cif_for_symbol,
    prepare_variadic_cif, promote_variadic_arg_type, resolve_symbol, strings_arg, unpack_struct_from, unpack_struct_into,
};
pub use error::{FfiErrorKindTag, alloc_ffi_error, alloc_ffi_error_kind, alloc_result_ffi_err};
pub use gate::DloadGate;

/// A library a runtime loaded with `FfiLoad`: its path and the signatures
/// declared on it, in id order. A spawned job's runtime loads its own copy
/// from this the first time it calls through the parent's handle (#2902).
#[derive(Clone, Debug)]
pub struct LibraryRecipe {
    pub(crate) path: String,
    pub(crate) signatures: Vec<FfiSignature>,
}

/// The program's [`LibraryRecipe`]s by the loading runtime's handle,
/// shared with every job it spawns.
pub type LibraryRecipes = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, LibraryRecipe>>>;
pub use read::read_ints;
#[cfg(not(target_family = "wasm"))]
pub use libloading::Library;
pub use registry::{HostCall, HostClosureFn, HostOp, NativeFn, Natives};
pub use resolve::{
    DLOAD_PRODUCTION_STEMS, dload_request_stem, is_libc_alias, is_production_dload_stem,
    library_candidates, platform_shared_lib_filename, resolve_library,
};
#[cfg(not(target_family = "wasm"))]
pub use stub::{CallStub, StubMaker, StubSig, ThunkMaker, ThunkState, coil_ffi_thunk_entry, install_call_stubs};
pub use static_libs::{StaticLibrary, StaticSymbol, install_static_symbols, static_library};
pub use runtime::{check_native_libraries, packaged_app_ffi_startup_check, probe_system_libffi};
pub use signature::{FfiError, FfiSignature, FfiSignatureBuilder};

#[cfg(all(test, not(target_os = "windows")))]
use std::path::{Path, PathBuf};

pub fn register_on_library(
    obj_lib: &mut crate::memory::ObjLibrary,
    sig: FfiSignature,
    layouts: &[crate::memory::CStructLayout],
) -> Result<usize, FfiError> {
    let prepared = match obj_lib.static_symbols {
        // A library linked into the executable: the address it recorded.
        // A symbol no `extern` block names is looked up in the process,
        // which holds a library linked by name.
        #[cfg(not(target_family = "wasm"))]
        Some(linked) if linked.contains_key(&sig.name) => {
            let mut prepared = prepare_cif(&sig, layouts)?;
            prepared.addr = libffi::middle::CodePtr::from_ptr(linked[&sig.name] as *mut std::ffi::c_void);
            prepared
        }
        _ => prepare_cif_for_symbol(&sig, &obj_lib.library, &sig.name, layouts)?,
    };
    let id = obj_lib.signatures.len();
    let name = sig.name.clone();
    obj_lib.signatures.push(crate::memory::RegisteredFunction {
        ffi_sig: sig,
        prepared,
    });
    obj_lib.by_name.insert(name, id);
    Ok(id)
}

/// Build `examples/sum.c` into the platform `libsum` filename if missing or stale.
/// Used by machine FFI tests so they do not depend on compiler integration tests
/// compiling the fixture as a side effect.
#[cfg(all(test, not(target_os = "windows")))]
pub(crate) fn ensure_examples_libsum() -> PathBuf {
    let lib_name = platform_shared_lib_filename("sum");
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("machine crate must have a parent (workspace root)");
    let sum_c = workspace_root.join("examples/sum.c");
    let libsum = workspace_root.join("examples").join(&lib_name);

    let needs_build = match (sum_c.metadata(), libsum.metadata()) {
        (Ok(src_meta), Ok(so_meta)) => src_meta.modified().ok() > so_meta.modified().ok(),
        (Ok(_), Err(_)) => true,
        _ => false,
    };
    if !needs_build && libsum.exists() {
        return libsum;
    }
    if !sum_c.exists() {
        return libsum;
    }

    let tmp = libsum.with_file_name(format!(
        ".{}.{}.tmp",
        lib_name,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));

    let mut cmd = std::process::Command::new("cc");
    #[cfg(target_os = "macos")]
    {
        cmd.arg("-dynamiclib");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        cmd.arg("-shared").arg("-fPIC");
    }
    #[cfg(target_os = "windows")]
    {
        cmd.arg("-shared");
    }
    let status = cmd.arg("-O2").arg("-o").arg(&tmp).arg(&sum_c).status();
    match status {
        Ok(s) if s.success() => {
            if std::fs::rename(&tmp, &libsum).is_err() {
                if !libsum.exists() {
                    let _ = std::fs::copy(&tmp, &libsum);
                }
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Ok(s) => {
            let _ = std::fs::remove_file(&tmp);
            if std::env::var_os("CI").is_some() {
                panic!(
                    "FFI soft-skip forbidden in CI: cc returned non-zero status {} building {lib_name}",
                    s.code().unwrap_or(-1)
                );
            }
            eprintln!(
                "skipping: cc returned non-zero status {} building {lib_name}",
                s.code().unwrap_or(-1)
            );
        }
        Err(e) => {
            if std::env::var_os("CI").is_some() {
                panic!("FFI soft-skip forbidden in CI: failed to invoke cc: {e}");
            }
            eprintln!("skipping: failed to invoke cc: {e}");
        }
    }
    libsum
}

/// Compile `examples/libsum` if needed; `None` means skip (never in CI).
#[cfg(all(test, not(target_os = "windows")))]
pub(crate) fn require_examples_libsum() -> Option<(String, PathBuf)> {
    let lib_name = platform_shared_lib_filename("sum");
    let lib_path = ensure_examples_libsum();
    if lib_path.exists() {
        Some((lib_name, lib_path))
    } else {
        if std::env::var_os("CI").is_some() {
            panic!("FFI soft-skip forbidden in CI: {lib_name} not built");
        }
        eprintln!("skipping: {lib_name} not built");
        None
    }
}

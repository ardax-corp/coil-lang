//! `///` doc stubs for the compiler builtins, one file per virtual module
//! (`builtin_docs/io/fs.coil` documents `io::fs`). Stubs are declarations with
//! empty bodies: they are parsed for their docs and signatures (the language
//! server's hover) and never compiled. Their examples follow the doc-test
//! rules in `builtin_docs/README.md`.

/// `(module path, stub source)` for every virtual module.
pub const MODULE_SOURCES: &[(&str, &str)] = &[
    ("prelude", include_str!("builtin_docs/prelude.coil")),
    ("prelude::ops", include_str!("builtin_docs/prelude/ops.coil")),
    ("prelude::math", include_str!("builtin_docs/prelude/math.coil")),
    ("prelude::task", include_str!("builtin_docs/prelude/task.coil")),
    ("prelude::process", include_str!("builtin_docs/prelude/process.coil")),
    ("prelude::signal", include_str!("builtin_docs/prelude/signal.coil")),
    ("prelude::thread", include_str!("builtin_docs/prelude/thread.coil")),
    ("prelude::ffi", include_str!("builtin_docs/prelude/ffi.coil")),
    ("prelude::hash", include_str!("builtin_docs/prelude/hash.coil")),
    ("prelude::num", include_str!("builtin_docs/prelude/num.coil")),
    ("mem::raw", include_str!("builtin_docs/mem/raw.coil")),
    ("mem::counting", include_str!("builtin_docs/mem/counting.coil")),
    ("mem::region", include_str!("builtin_docs/mem/region.coil")),
    ("mem::host", include_str!("builtin_docs/mem/host.coil")),
    ("mem::os", include_str!("builtin_docs/mem/os.coil")),
    ("io", include_str!("builtin_docs/io.coil")),
    ("io::fs", include_str!("builtin_docs/io/fs.coil")),
    ("io::tty", include_str!("builtin_docs/io/tty.coil")),
    ("io::net::tcp", include_str!("builtin_docs/io/net/tcp.coil")),
    ("io::net::udp", include_str!("builtin_docs/io/net/udp.coil")),
    ("string", include_str!("builtin_docs/string.coil")),
    ("thread", include_str!("builtin_docs/thread.coil")),
    ("gc", include_str!("builtin_docs/gc.coil")),
    ("env", include_str!("builtin_docs/env.coil")),
    ("clock", include_str!("builtin_docs/clock.coil")),
    ("target", include_str!("builtin_docs/target.coil")),
    ("symbol", include_str!("builtin_docs/symbol.coil")),
    ("entropy", include_str!("builtin_docs/entropy.coil")),
    ("key_index", include_str!("builtin_docs/key_index.coil")),
    ("ffi", include_str!("builtin_docs/ffi.coil")),
    ("ffi::types", include_str!("builtin_docs/ffi/types.coil")),
];

/// The primitive types (`int`, `string`, …), in scope everywhere.
pub const TYPES_SOURCE: &str = include_str!("builtin_docs/types.coil");

/// Keyword docs: one `## word` section per keyword.
pub const KEYWORDS: &str = include_str!("builtin_docs/keywords.md");

/// `(module path, file, source)` of the modules written in Coil and embedded
/// in the compiler, for documentation.
fn embedded_modules() -> [(&'static str, &'static str, &'static str); 11] {
    use crate::macros as m;
    [
        (m::MACRO_MODULE, "macro", m::MACRO_SOURCE),
        (m::DERIVE_MODULE, "derive", m::DERIVE_SOURCE),
        (m::TASK_MODULE, "task", m::TASK_SOURCE),
        (m::PROCESS_MODULE, "process", m::PROCESS_SOURCE),
        (m::SIMD_MODULE, "simd", m::SIMD_SOURCE),
        (m::SIGNAL_MODULE, "signal", m::SIGNAL_SOURCE),
        (m::ARBITRARY_MODULE, "arbitrary", m::ARBITRARY_SOURCE),
        (m::CORE_MODULE, "core", m::CORE_SOURCE),
        (m::THREAD_LOCKS_MODULE, "thread_locks", m::THREAD_LOCKS_SOURCE),
        (m::FFI_BUFFERS_MODULE, "ffi_buffers", m::FFI_BUFFERS_SOURCE),
        (m::STREAM_IO_MODULE, "stream_io", m::STREAM_IO_SOURCE),
    ]
}

/// Everything above as one JSON object (`coil builtin-docs`), so that
/// `coil-doc`, which lives in spool, documents the builtins of the coil it
/// runs beside: `modules` (`path`, `file` in this repository, `source`, and
/// `stub` for declarations with empty bodies), `types` (`file`, `source`)
/// and `keywords` (Markdown).
pub fn to_json() -> String {
    let stubs = MODULE_SOURCES.iter().map(|(path, source)| {
        let file = format!("compiler/src/builtin_docs/{}.coil", path.replace("::", "/"));
        serde_json::json!({ "path": path, "file": file, "source": source, "stub": true })
    });
    let embedded = embedded_modules().into_iter().map(|(path, file, source)| {
        let file = format!("compiler/src/prelude/{file}.coil");
        serde_json::json!({ "path": path, "file": file, "source": source, "stub": false })
    });
    serde_json::json!({
        "modules": stubs.chain(embedded).collect::<Vec<_>>(),
        "types": { "file": "compiler/src/builtin_docs/types.coil", "source": TYPES_SOURCE },
        "keywords": KEYWORDS,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    /// Each `file` is in this repository and holds the `source` beside it.
    #[test]
    fn json_names_the_files_it_embeds() {
        let json: serde_json::Value = serde_json::from_str(&super::to_json()).unwrap();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let modules = json["modules"].as_array().unwrap();
        assert!(modules.iter().any(|m| m["path"] == "io::fs" && m["stub"] == true));
        assert!(modules.iter().any(|m| m["path"] == "task" && m["stub"] == false));
        for entry in modules.iter().chain([&json["types"]]) {
            let file = entry["file"].as_str().unwrap();
            let text = std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
            assert_eq!(entry["source"], text, "{file}");
        }
        assert!(json["keywords"].as_str().unwrap().contains("## "));
    }

    /// Adds `module::owner::name` of every documented item of a stub.
    fn documented(module: &str, owner: &str, item: &parser::ast::Output<'_>, out: &mut Vec<String>) {
        use parser::ast::Expression as E;
        let bare = |name: &str| name.split('<').next().unwrap_or(name).rsplit("::").next().unwrap_or(name).trim().to_string();
        let mut add = |owner: &str, name: &str, docs: &[&str]| {
            if docs.iter().any(|d| !d.trim().is_empty()) {
                out.push(if owner.is_empty() { format!("{module}::{name}") } else { format!("{owner}.{name}") });
            }
        };
        match item.1.as_ref() {
            E::Function { name, docs, .. } => add(owner, name, docs),
            E::Class { name, docs, .. } | E::TypeAlias { name, docs, .. } => add(owner, name, docs),
            E::EnumDecl { name, docs, variants, .. } => {
                add(owner, name, docs);
                for variant in variants {
                    if let E::EnumVariant { name: variant, docs, .. } = variant.1.as_ref() {
                        add(&bare(name), variant, docs);
                    }
                }
            }
            E::TypeClass { name, docs, methods, .. } => {
                add(owner, name, docs);
                methods.iter().for_each(|m| documented(module, name, m, out));
            }
            E::Implementation { owner, methods, .. } => {
                let owner = bare(owner);
                methods.iter().for_each(|m| documented(module, &owner, m, out));
            }
            E::Method(_, inner) => documented(module, owner, inner, out),
            _ => {}
        }
    }

    /// The language server (`coil-lsp`, in spool) shows these on hover and
    /// tests each builtin there; a new one without docs fails here first.
    #[test]
    fn every_builtin_is_documented() {
        let mut have = Vec::new();
        for (module, source) in super::MODULE_SOURCES.iter().chain([&("", super::TYPES_SOURCE)]) {
            let ast = parser::Pratt::default().parse(source).unwrap_or_else(|e| panic!("{module}: {}", e.message()));
            let parser::ast::Expression::Program(items) = ast.1.as_ref() else { panic!("{module}: no program") };
            items.iter().for_each(|item| documented(module, "", item, &mut have));
        }
        let mut want: Vec<String> = crate::VirtualModules::new()
            .all_exports()
            .map(|(module, export)| format!("{module}::{}", export.short_name()))
            .collect();
        for (owner, variants) in [
            (common::BUILTIN_OPTION_ENUM, common::BUILTIN_OPTION_VARIANTS),
            (common::BUILTIN_RESULT_ENUM, common::BUILTIN_RESULT_VARIANTS),
            (common::BUILTIN_IO_ERROR_ENUM, common::BUILTIN_IO_ERROR_VARIANTS),
            (common::BUILTIN_TTY_ERROR_ENUM, common::BUILTIN_TTY_ERROR_VARIANTS),
            (common::BUILTIN_STRING_ERROR_ENUM, common::BUILTIN_STRING_ERROR_VARIANTS),
            (common::BUILTIN_THREAD_ERROR_ENUM, common::BUILTIN_THREAD_ERROR_VARIANTS),
            (common::BUILTIN_CHANNEL_ERROR_ENUM, common::BUILTIN_CHANNEL_ERROR_VARIANTS),
            (common::BUILTIN_LOCK_ERROR_ENUM, common::BUILTIN_LOCK_ERROR_VARIANTS),
            (common::BUILTIN_ENV_ERROR_ENUM, common::BUILTIN_ENV_ERROR_VARIANTS),
            (common::BUILTIN_FFI_ERROR_KIND_ENUM, common::BUILTIN_FFI_ERROR_KIND_VARIANTS),
        ] {
            let owner = owner.rsplit("::").next().unwrap_or(owner);
            want.extend(variants.iter().map(|v| format!("{owner}.{v}")));
        }
        want.retain(|name| !have.contains(name));
        assert!(want.is_empty(), "builtins without docs in compiler/src/builtin_docs/: {want:#?}");
    }
}

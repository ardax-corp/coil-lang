//! Libraries to modules to documented items: which files make a module,
//! which declarations are API, impl blocks merged into their types, and
//! overloads grouped.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::extract::{self, RawFile, RawItem, RawUse};
use crate::model::Origin;

/// Where a library's sources are.
#[derive(Debug, Clone)]
pub struct LibrarySpec {
    pub key: String,
    pub name: String,
    pub origin: Origin,
    pub repo: Option<String>,
    pub commit: Option<String>,
    /// `.coil` sources: `root/a/b.coil` is module `a::b`.
    pub root: Option<PathBuf>,
    /// Single files given on the command line (module = file stem).
    pub files: Vec<PathBuf>,
    /// Source paths in links are relative to this directory.
    pub repo_dir: PathBuf,
    /// `https://.../blob/{commit}/{path}#L{line}`.
    pub source_url: Option<String>,
    /// Module intro files: `<dir>/<a>/<b>.md` for module `a::b`.
    pub intros: Option<PathBuf>,
    pub deps: Vec<String>,
    /// Prefix -> library key, for dependencies imported under a prefix.
    pub prefixes: BTreeMap<String, String>,
    /// Builtins: the compiler's virtual modules, primitive types and
    /// keywords (embedded in this binary, or read from a coil-lang checkout).
    pub builtins: Option<BuiltinSource>,
    /// Every declaration, documented or not.
    pub all: bool,
    /// Modules auto-imported (no `use` needed), besides the builtin prelude.
    pub auto_modules: Vec<String>,
    /// Output subdirectory.
    pub out: String,
    /// URL prefix for absolute links.
    pub base_url: String,
    pub vars: serde_json::Map<String, serde_json::Value>,
    /// Link target only: pages are not written.
    pub external: bool,
}

#[derive(Debug, Clone)]
pub enum BuiltinSource {
    /// The doc stubs compiled into this binary.
    Embedded,
    /// A coil-lang checkout (its `compiler/src/builtin_docs.rs` lists them).
    Checkout(PathBuf),
}

/// A file of a module.
#[derive(Debug, Clone)]
pub struct ModFile {
    /// Path relative to the library's `repo_dir` (for source links).
    pub rel: String,
    pub source: String,
    /// A doc stub: every item is API.
    pub stub: bool,
}

/// A module while it is being built.
#[derive(Debug, Clone)]
pub struct BuildModule {
    pub path: String,
    pub origin: Origin,
    pub auto: bool,
    pub files: Vec<ModFile>,
    pub items: Vec<Item>,
    pub reexports: Vec<RawUse>,
    pub docs: String,
    pub title: Option<String>,
    pub description: Option<String>,
}

/// A collected item (declaration plus where it came from).
#[derive(Debug, Clone)]
pub struct Item {
    pub raw: RawItem,
    pub file: String,
    pub stub: bool,
    pub members: Vec<Item>,
    pub trait_impls: Vec<RawTraitImpl>,
    pub overloads: Vec<Item>,
}

/// `impl Trait for T` (or a derive) on a collected type.
#[derive(Debug, Clone)]
pub struct RawTraitImpl {
    pub trait_name: String,
    pub target: String,
    pub derived: bool,
    /// File and line of the impl block.
    pub at: Option<(String, usize)>,
}

/// One builtin module file: module path, file (relative to coil-lang),
/// source, whether it is a doc stub, origin.
type BuiltinFile = (String, String, String, bool, Origin);

impl Item {
    fn new(raw: RawItem, file: &str, stub: bool) -> Item {
        let members = raw.members.iter().map(|m| Item::new(m.clone(), file, stub)).collect();
        Item { raw, file: file.to_owned(), stub, members, trait_impls: Vec::new(), overloads: Vec::new() }
    }
    pub fn name(&self) -> &str {
        &self.raw.name
    }
    pub fn kind(&self) -> &str {
        &self.raw.kind
    }
}

#[derive(Debug, Clone)]
pub struct BuiltLibrary {
    pub spec: LibrarySpec,
    pub modules: Vec<BuildModule>,
    /// Files that did not parse: (path, message).
    pub errors: Vec<(String, String)>,
}

/// Modules of the builtins that user code never names: natives the
/// `task`, `process` and `signal` modules wrap.
const INTERNAL_BUILTINS: &[&str] = &["prelude::task", "prelude::process", "prelude::signal"];

fn add_module<'m>(mods: &'m mut Vec<BuildModule>, path: &str, origin: Origin, auto: bool) -> &'m mut BuildModule {
    if let Some(i) = mods.iter().position(|m| m.path == path) {
        return &mut mods[i];
    }
    mods.push(BuildModule {
        path: path.to_owned(),
        origin,
        auto,
        files: Vec::new(),
        items: Vec::new(),
        reexports: Vec::new(),
        docs: String::new(),
        title: None,
        description: None,
    });
    mods.last_mut().unwrap()
}

/// Every `.coil` file under `dir`, sorted by path.
pub fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return out };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else if p.extension().is_some_and(|x| x == "coil" || x == "hy") {
            out.push(p);
        }
    }
    out.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
    out
}

fn rel_to(path: &Path, base: &Path) -> String {
    let p = path.strip_prefix(base).unwrap_or(path);
    p.to_string_lossy().replace('\\', "/")
}

/// Builtin modules: `(module path, file relative to coil-lang, source, stub)`.
fn builtin_files(source: &BuiltinSource) -> Result<Vec<BuiltinFile>, String> {
    let mut out = Vec::new();
    match source {
        BuiltinSource::Embedded => {
            for (path, text) in compiler::builtin_docs::MODULE_SOURCES {
                let file = format!("compiler/src/builtin_docs/{}.coil", path.replace("::", "/"));
                out.push(((*path).to_owned(), file, (*text).to_owned(), true, Origin::Builtin));
            }
            use compiler::macros as m;
            let embedded = [
                (m::MACRO_MODULE, m::MACRO_SOURCE, "macro"),
                (m::DERIVE_MODULE, m::DERIVE_SOURCE, "derive"),
                (m::TASK_MODULE, m::TASK_SOURCE, "task"),
                (m::PROCESS_MODULE, m::PROCESS_SOURCE, "process"),
                (m::SIMD_MODULE, m::SIMD_SOURCE, "simd"),
                (m::SIGNAL_MODULE, m::SIGNAL_SOURCE, "signal"),
                (m::ARBITRARY_MODULE, m::ARBITRARY_SOURCE, "arbitrary"),
                (m::CORE_MODULE, m::CORE_SOURCE, "core"),
                (m::THREAD_LOCKS_MODULE, m::THREAD_LOCKS_SOURCE, "thread_locks"),
                (m::FFI_BUFFERS_MODULE, m::FFI_BUFFERS_SOURCE, "ffi_buffers"),
                (m::STREAM_IO_MODULE, m::STREAM_IO_SOURCE, "stream_io"),
            ];
            for (module, text, file) in embedded {
                out.push((module.to_owned(), format!("compiler/src/prelude/{file}.coil"), text.to_owned(), false, Origin::Embedded));
            }
        }
        BuiltinSource::Checkout(dir) => {
            let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).map_err(|e| format!("{}: {e}", dir.join(rel).display()));
            let docs_rs = read("compiler/src/builtin_docs.rs")?;
            for (path, file) in scan_pairs(&docs_rs, "(\"", "include_str!(\"") {
                let rel = format!("compiler/src/{file}");
                out.push((path, rel.clone(), read(&rel)?, true, Origin::Builtin));
            }
            let macros_rs = read("compiler/src/macros/mod.rs")?;
            let mut names = HashMap::new();
            let mut sources = Vec::new();
            for line in macros_rs.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("pub const ") {
                    if let Some((key, value)) = rest.split_once("_MODULE: &str = \"") {
                        names.insert(key.to_owned(), value.trim_end_matches("\";").to_owned());
                    } else if let Some((key, value)) = rest.split_once("_SOURCE: &str = include_str!(\"") {
                        sources.push((key.to_owned(), value.trim_end_matches("\");").to_owned()));
                    }
                }
            }
            for (key, file) in sources {
                let Some(module) = names.get(&key) else { continue };
                let rel = normalize_rel(&format!("compiler/src/macros/{file}"));
                out.push((module.clone(), rel.clone(), read(&rel)?, false, Origin::Embedded));
            }
        }
    }
    Ok(out)
}

/// `("a::b", include_str!("x.coil"))` pairs in a Rust source.
fn scan_pairs(text: &str, a: &str, b: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix(a) else { continue };
        let Some((path, rest)) = rest.split_once('"') else { continue };
        let Some(at) = rest.find(b) else { continue };
        let file = &rest[at + b.len()..];
        let Some((file, _)) = file.split_once('"') else { continue };
        if path.chars().all(|c| c.is_ascii_lowercase() || c == ':' || c == '_') {
            out.push((path.to_owned(), file.to_owned()));
        }
    }
    out
}

/// `a/b/../c` -> `a/c`.
fn normalize_rel(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            ".." => {
                parts.pop();
            }
            "." | "" => {}
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// Read a library's files into modules (no items yet).
pub fn discover(spec: &LibrarySpec) -> Result<Vec<BuildModule>, String> {
    let mut mods = Vec::new();
    if let Some(b) = &spec.builtins {
        for (path, file, text, stub, origin) in builtin_files(b)? {
            if INTERNAL_BUILTINS.contains(&path.as_str()) || path == "derive" {
                continue;
            }
            // `core` (Option / Result methods) is part of the prelude.
            let target = if path == "core" { "prelude".to_owned() } else { path };
            let auto = target == "prelude" || target.starts_with("prelude::");
            add_module(&mut mods, &target, origin, auto).files.push(ModFile { rel: file, source: text, stub });
        }
    }
    if let Some(root) = &spec.root {
        for f in walk(root) {
            let rel = rel_to(&f, root);
            let path = rel.trim_end_matches(".coil").trim_end_matches(".hy").replace('/', "::");
            let source = std::fs::read_to_string(&f).map_err(|e| format!("{}: {e}", f.display()))?;
            let auto = spec.auto_modules.contains(&path);
            add_module(&mut mods, &path, spec.origin, auto).files.push(ModFile { rel: rel_to(&f, &spec.repo_dir), source, stub: false });
        }
    }
    for f in &spec.files {
        let stem = f.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let source = std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?;
        add_module(&mut mods, &stem, spec.origin, false).files.push(ModFile { rel: rel_to(f, &spec.repo_dir), source, stub: false });
    }
    // Modules with no file of their own (`io::net`).
    let paths: Vec<(String, Origin)> = mods.iter().map(|m| (m.path.clone(), m.origin)).collect();
    for (path, origin) in paths {
        let segs: Vec<&str> = path.split("::").collect();
        for k in 1..segs.len() {
            add_module(&mut mods, &segs[..k].join("::"), origin, false);
        }
    }
    Ok(mods)
}

fn hidden_name(name: &str) -> bool {
    name.starts_with("__")
}

/// `#[doc(hidden)]`, or (packages) a `// Internal ...` comment and no docs.
fn hidden_item(item: &RawItem, origin: Origin) -> bool {
    if item.attrs.iter().any(|a| a == "doc") {
        return true;
    }
    origin == Origin::Package && item.docs.is_empty() && item.comment.to_lowercase().starts_with("internal")
}

/// Parse every module's files and decide what is documented.
pub fn build(spec: LibrarySpec) -> Result<BuiltLibrary, String> {
    let mut modules = discover(&spec)?;
    let mut errors = Vec::new();
    let mut pending: Vec<(usize, Item)> = Vec::new();
    for (mi, module) in modules.iter_mut().enumerate() {
        let mut types: Vec<Item> = Vec::new();
        let mut loose: Vec<Item> = Vec::new();
        let mut impls: Vec<Item> = Vec::new();
        for f in &module.files {
            let parsed: RawFile = match extract::extract(&f.source) {
                Ok(p) => p,
                Err(e) => {
                    errors.push((f.rel.clone(), e));
                    continue;
                }
            };
            if module.docs.is_empty() && !parsed.module_docs.is_empty() {
                module.docs = parsed.module_docs.clone();
            }
            module.reexports.extend(parsed.uses.into_iter().filter(|u| u.public));
            for mut raw in parsed.items {
                if hidden_item(&raw, module.origin) {
                    continue;
                }
                let origin = module.origin;
                raw.members.retain(|m| !hidden_item(m, origin));
                let item = Item::new(raw, &f.rel, f.stub);
                if item.kind() == "impl" {
                    impls.push(item);
                } else if matches!(item.kind(), "class" | "enum" | "trait") {
                    if let Some(prev) = types.iter_mut().find(|t| t.name() == item.name()) {
                        // The same type in a stub and an embedded module
                        // (Option, Result): richer docs, members merged.
                        if prev.raw.docs.is_empty() || (!item.raw.docs.is_empty() && item.raw.docs.len() > prev.raw.docs.len() && !prev.stub) {
                            prev.raw.docs = item.raw.docs.clone();
                        }
                        for m in item.members {
                            if !prev.members.iter().any(|p| p.kind() == m.kind() && p.name() == m.name()) {
                                prev.members.push(m);
                            }
                        }
                    } else {
                        types.push(item);
                    }
                } else {
                    loose.push(item);
                }
            }
        }
        for imp in impls {
            match types.iter_mut().find(|t| t.name() == imp.name()) {
                Some(ty) => attach_impl(ty, imp),
                None => pending.push((mi, imp)),
            }
        }
        // Module constants cannot always carry `///`: their plain `//`
        // comment is their doc. Packages document with `///` only.
        if module.origin != Origin::Package {
            for it in &mut loose {
                if it.kind() == "const" && it.raw.docs.is_empty() && !it.raw.comment.is_empty() {
                    it.raw.docs = it.raw.comment.clone();
                }
            }
        }
        let documented_members = |it: &Item| it.members.iter().any(|m| m.raw.public && !m.raw.docs.is_empty() && !hidden_name(m.name()));
        let keep = |it: &Item| !hidden_name(it.name()) && (spec.all || it.stub || !it.raw.docs.is_empty() || documented_members(it));
        let mut items: Vec<Item> = Vec::new();
        let mut rest_types = Vec::new();
        for t in types {
            if keep(&t) {
                items.push(t);
            } else {
                rest_types.push(t);
            }
        }
        // Types first, then the rest, as the website lists them.
        let mut kept_loose = Vec::new();
        for l in loose {
            if keep(&l) {
                kept_loose.push(l);
            }
        }
        items.extend(kept_loose);
        // A type without docs of its own is still API when documented API
        // in this module names it.
        loop {
            let text: String = items.iter().flat_map(signatures).collect::<Vec<_>>().join("\n");
            let Some(i) = rest_types.iter().position(|t| !hidden_name(t.name()) && contains_word(&text, t.name())) else {
                break;
            };
            let t = rest_types.remove(i);
            items.push(t);
        }
        module.items = items;
        // Pending impls on types promoted late.
        let mut still = Vec::new();
        for (pmi, imp) in pending.drain(..) {
            if pmi == mi
                && let Some(ty) = module.items.iter_mut().find(|t| t.name() == imp.name() && matches!(t.kind(), "class" | "enum" | "trait"))
            {
                attach_impl(ty, imp);
                continue;
            }
            still.push((pmi, imp));
        }
        pending = still;
    }
    // An impl for a type in another module of the same library.
    for (_, imp) in pending {
        if let Some(ty) = modules
            .iter_mut()
            .flat_map(|m| m.items.iter_mut())
            .find(|t| t.name() == imp.name() && matches!(t.kind(), "class" | "enum" | "trait"))
        {
            attach_impl(ty, imp);
        }
    }
    // Derives become trait implementations.
    for m in &mut modules {
        for it in &mut m.items {
            for d in it.raw.derives.clone() {
                let target = if it.raw.generics.is_empty() { it.raw.name.clone() } else { format!("{}<{}>", it.raw.name, it.raw.generics) };
                it.trait_impls.push(RawTraitImpl { trait_name: d, target, derived: true, at: None });
            }
        }
    }
    // Overloads: the same name twice (`assert!` with and without a message).
    for m in &mut modules {
        let mut out: Vec<Item> = Vec::new();
        for it in std::mem::take(&mut m.items) {
            if let Some(prev) = out.iter_mut().find(|p| p.kind() == it.kind() && p.name() == it.name()) {
                if prev.raw.docs.is_empty() {
                    prev.raw.docs = it.raw.docs.clone();
                }
                prev.overloads.push(it);
            } else {
                out.push(it);
            }
        }
        m.items = out;
    }
    if let Some(BuiltinSource::Embedded | BuiltinSource::Checkout(_)) = &spec.builtins {
        add_types_and_keywords(&spec, &mut modules)?;
    }
    // Intro files.
    if let Some(dir) = &spec.intros {
        for m in &mut modules {
            let f = dir.join(format!("{}.md", m.path.replace("::", "/")));
            if let Ok(text) = std::fs::read_to_string(&f) {
                let (meta, body) = split_frontmatter(&text);
                m.title = meta.get("title").cloned();
                m.description = meta.get("description").cloned();
                if !body.trim().is_empty() {
                    m.docs = body.trim().to_owned();
                }
            }
        }
    }
    // `//!` docs: their first paragraph is the module's description.
    for m in &mut modules {
        if m.description.is_none() && !m.docs.is_empty() && spec.intros.is_none() {
            let first = m.docs.split("\n\n").next().unwrap_or("").replace('\n', " ");
            m.description = Some(first.trim().to_owned()).filter(|s| !s.is_empty());
        }
    }
    Ok(BuiltLibrary { spec, modules, errors })
}

fn attach_impl(ty: &mut Item, imp: Item) {
    if let Some(t) = &imp.raw.trait_name {
        ty.trait_impls.push(RawTraitImpl {
            trait_name: t.clone(),
            target: imp.raw.target.clone().unwrap_or_default(),
            derived: false,
            at: Some((imp.file.clone(), imp.raw.line)),
        });
        return;
    }
    for m in imp.members {
        if ty.members.iter().any(|p| p.name() == m.name() && p.kind() == m.kind()) {
            continue;
        }
        ty.members.push(m);
    }
}

/// Signatures an item exposes: its own and its public members'.
fn signatures(it: &Item) -> Vec<String> {
    let mut out = vec![it.raw.signature.clone()];
    for m in &it.members {
        if m.raw.public || m.kind() == "variant" {
            out.push(m.raw.signature.clone());
        }
    }
    out
}

fn contains_word(text: &str, word: &str) -> bool {
    let mut from = 0;
    while let Some(i) = text[from..].find(word) {
        let at = from + i;
        let before = at == 0 || !text[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_');
        let after = !text[at + word.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_');
        if before && after {
            return true;
        }
        from = at + word.len();
    }
    false
}

/// `---\nkey: value\n---\nbody` -> (map, body).
pub fn split_frontmatter(text: &str) -> (BTreeMap<String, String>, String) {
    let mut meta = BTreeMap::new();
    if let Some(rest) = text.strip_prefix("---\n")
        && let Some(end) = rest.find("\n---")
    {
        for line in rest[..end].lines() {
            if let Some((k, v)) = line.split_once(':') {
                let v = v.trim();
                let v = v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(v);
                meta.insert(k.trim().to_owned(), v.to_owned());
            }
        }
        let body = rest[end + 4..].strip_prefix('\n').unwrap_or(&rest[end + 4..]);
        return (meta, body.to_owned());
    }
    (meta, text.to_owned())
}

/// The `types` (primitive types) and `keywords` pseudo modules.
fn add_types_and_keywords(spec: &LibrarySpec, modules: &mut Vec<BuildModule>) -> Result<(), String> {
    let (types_src, types_file, keywords_src) = match spec.builtins.as_ref().unwrap() {
        BuiltinSource::Embedded => (
            compiler::builtin_docs::TYPES_SOURCE.to_owned(),
            "compiler/src/builtin_docs/types.coil".to_owned(),
            compiler::builtin_docs::KEYWORDS.to_owned(),
        ),
        BuiltinSource::Checkout(dir) => {
            let file = ["types.coil", "types.hy"]
                .iter()
                .map(|f| format!("compiler/src/builtin_docs/{f}"))
                .find(|f| dir.join(f).exists())
                .unwrap_or_else(|| "compiler/src/builtin_docs/types.coil".to_owned());
            let t = std::fs::read_to_string(dir.join(&file)).map_err(|e| format!("{file}: {e}"))?;
            let k = std::fs::read_to_string(dir.join("compiler/src/builtin_docs/keywords.md")).map_err(|e| format!("keywords.md: {e}"))?;
            (t, file, k)
        }
    };
    let parsed = extract::extract(&types_src).map_err(|e| format!("{types_file}: {e}"))?;
    let items = parsed
        .items
        .into_iter()
        .map(|mut raw| {
            raw.kind = "primitive".into();
            Item::new(raw, &types_file, true)
        })
        .collect();
    let m = add_module(modules, "types", Origin::Builtin, true);
    m.items = items;
    let mut keywords = Vec::new();
    let mut cur: Option<RawItem> = None;
    let mut body: Vec<&str> = Vec::new();
    for (n, line) in keywords_src.lines().enumerate() {
        if let Some(word) = line.strip_prefix("## ") {
            if let Some(mut k) = cur.take() {
                k.docs = body.join("\n").trim().to_owned();
                keywords.push(k);
            }
            body.clear();
            cur = Some(RawItem { kind: "keyword".into(), name: word.trim().to_owned(), line: n + 1, public: true, ..RawItem::default() });
        } else if cur.is_some() {
            body.push(line);
        }
    }
    if let Some(mut k) = cur.take() {
        k.docs = body.join("\n").trim().to_owned();
        keywords.push(k);
    }
    let m = add_module(modules, "keywords", Origin::Builtin, true);
    m.items = keywords.into_iter().map(|k| Item::new(k, "compiler/src/builtin_docs/keywords.md", true)).collect();
    Ok(())
}

/// Names of the members a type page shows: public methods (all of a stub
/// or trait), variants, associated types, public fields.
pub fn visible_member(ty: &Item, m: &Item) -> bool {
    if hidden_name(m.name()) {
        return false;
    }
    match m.kind() {
        "variant" | "associated type" => true,
        "field" => m.raw.public,
        _ if ty.kind() == "trait" => true,
        _ => m.raw.public || m.stub,
    }
}

/// Modules that get a page: they or a module below them have items.
pub fn has_page(modules: &[BuildModule], path: &str) -> bool {
    modules.iter().any(|m| (m.path == path || m.path.starts_with(&format!("{path}::"))) && !m.items.is_empty())
}


#[test]
fn hidden_bindings_and_members() {
    let file = extract::extract(r#"
/// Still hidden.
#[doc(hidden)]
const LIMIT: int = 4;
#[doc(hidden)]
static let COUNT: int = 0;
class Point {
    pub x: float,
    #[doc(hidden)]
    pub cache: int,
    // Internal. Derived state.
    pub temp: int,
}
enum Color {
    Red,
    #[doc(hidden)]
    Reserved(int),
    // Internal. Future option.
    Other,
}
"#).unwrap();
    let [limit, count, point, color] = file.items.as_slice() else { panic!("{file:?}") };
    for origin in [Origin::Project, Origin::Package] {
        assert!(hidden_item(limit, origin));
        assert!(hidden_item(count, origin));
        for ty in [point, color] {
            let [visible, hidden, internal] = ty.members.as_slice() else { panic!("{ty:?}") };
            assert!(!hidden_item(visible, origin));
            assert!(hidden_item(hidden, origin));
            assert_eq!(hidden_item(internal, origin), origin == Origin::Package);
        }
    }
}

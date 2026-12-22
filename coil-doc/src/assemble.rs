//! Built libraries to the [`DocSet`]: ids, page paths, links between items
//! (within a library and into the libraries it depends on), trait
//! implementors and re-export targets.

use std::collections::{HashMap, HashSet};

use crate::docs;
use crate::extract::bare;
use crate::library::{self, BuildModule, BuiltLibrary, Item as BItem};
use crate::model::{self, Clause, DocSet, Docs, Implementor, Item, Library, Module, Overload, Param, Reexport, Source, TraitImpl};

/// Kinds that are types: their pages hold members.
const TYPE_KINDS: &[&str] = &["class", "enum", "trait", "type", "primitive"];

/// `io::fs` -> `io/fs`.
pub fn mod_slug(path: &str) -> String {
    path.replace("::", "/")
}

/// A name as a file name: anything but `[A-Za-z0-9_]` as `_<hex>`.
pub fn slug_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else {
            out.push_str(&format!("_{:x}", c as u32));
        }
    }
    out
}

pub fn item_id(lib: &str, module: &str, name: &str) -> String {
    format!("{lib}/{module}::{name}")
}

pub fn module_id(lib: &str, module: &str) -> String {
    format!("{lib}/{module}")
}

/// Per library: the names `code` spans may use, to item ids.
struct Index {
    keys: HashMap<String, String>,
    deps: Vec<String>,
    /// Prefix -> library key of a dependency imported under a prefix.
    prefixes: std::collections::BTreeMap<String, String>,
    /// Module paths that exist (for parent-relative lookups).
    modules: Vec<String>,
}

impl Index {
    fn put(&mut self, key: String, id: String) {
        self.keys.entry(key).or_insert(id);
    }
}

/// Where a link is written: the scope its names resolve in.
pub struct Ctx<'a> {
    pub lib: &'a str,
    pub module: &'a str,
    pub ty: Option<&'a str>,
    /// The page being written: a link to it is left as code.
    pub this: &'a str,
    pub params: HashSet<String>,
}

/// Names to item ids, per library.
pub struct Resolver {
    libs: HashMap<String, Index>,
}

impl Resolver {
    /// The index of an assembled set (the same names [`assemble`] links).
    pub fn from_set(set: &DocSet) -> Resolver {
        let mut libs = HashMap::new();
        for lib in &set.libraries {
            let key = &lib.key;
            let mut idx = Index { keys: HashMap::new(), deps: lib.deps.clone(), prefixes: lib.prefixes.clone(), modules: lib.modules.iter().map(|m| m.path.clone()).collect() };
            if let Some(types) = lib.modules.iter().find(|m| m.path == "types" && m.origin == model::Origin::Builtin) {
                for it in &types.items {
                    idx.put(it.name.clone(), it.id.clone());
                }
            }
            for m in &lib.modules {
                if m.path == "keywords" {
                    continue;
                }
                if m.has_page {
                    idx.put(m.path.clone(), module_id(key, &m.path));
                }
                for it in &m.items {
                    idx.put(format!("{}::{}", m.path, it.name), it.id.clone());
                    if it.kind == "macro" {
                        idx.put(format!("{}::{}!", m.path, it.name), it.id.clone());
                    }
                    if m.auto {
                        idx.put(it.name.clone(), it.id.clone());
                        if it.kind == "macro" {
                            idx.put(format!("{}!", it.name), it.id.clone());
                        }
                    }
                    for mem in &it.members {
                        if matches!(mem.kind.as_str(), "field" | "associated type") {
                            continue;
                        }
                        for sep in ["::", "."] {
                            idx.put(format!("{}::{}{sep}{}", m.path, it.name, mem.name), mem.id.clone());
                            if m.auto {
                                idx.put(format!("{}{sep}{}", it.name, mem.name), mem.id.clone());
                            }
                        }
                    }
                }
            }
            libs.insert(key.clone(), idx);
        }
        Resolver { libs }
    }

    /// The id `code` names when written in `cx`.
    pub fn resolve(&self, code: &str, cx: &Ctx<'_>) -> Option<String> {
        if cx.params.contains(code) {
            return None;
        }
        let c = code.strip_suffix("()").unwrap_or(code);
        let c = strip_generics(c);
        let ok = c.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
            && c.trim_end_matches('!').chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == ':' || ch == '.');
        if !ok {
            return None;
        }
        let here = self.libs.get(cx.lib);
        // `stdlib::io::sync` where this library imports the stdlib under
        // `stdlib`: that library's `io::sync`, and nothing else.
        if let Some((head, rest)) = c.split_once("::")
            && let Some(dep) = here.and_then(|l| l.prefixes.get(head))
        {
            let lib = self.libs.get(dep)?;
            let id = lib.keys.get(rest)?;
            return (id != cx.this).then(|| id.clone());
        }
        let mut order = vec![cx.lib.to_owned()];
        // A prefixed dependency is reached through its prefix only.
        order.extend(
            here.map(|l| l.deps.iter().filter(|d| !l.prefixes.values().any(|p| p == *d)).cloned().collect::<Vec<_>>())
                .unwrap_or_default(),
        );
        let libs: Vec<&Index> = order.iter().filter_map(|k| self.libs.get(k)).collect();
        let mut tries = Vec::new();
        if let Some(ty) = cx.ty {
            tries.push(format!("{}::{ty}::{c}", cx.module));
            tries.push(format!("{}::{ty}.{c}", cx.module));
        }
        tries.push(format!("{}::{c}", cx.module));
        tries.push(c.clone());
        // `io::open` written relative to a parent module, `fs::read_dir`
        // from `io`.
        let head = c.split("::").next().unwrap_or("");
        for lib in &libs {
            for m in &lib.modules {
                if let Some(parent) = m.strip_suffix(&format!("::{head}")) {
                    tries.push(format!("{parent}::{c}"));
                }
            }
        }
        for t in &tries {
            for lib in &libs {
                if let Some(id) = lib.keys.get(t) {
                    if id == cx.this {
                        break;
                    }
                    return Some(id.clone());
                }
            }
        }
        None
    }
}

/// `Vec<T>::push` -> `Vec::push`.
fn strip_generics(text: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for ch in text.chars() {
        match ch {
            '<' => depth += 1,
            '>' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

fn is_type(kind: &str) -> bool {
    TYPE_KINDS.contains(&kind)
}

/// Page paths of a module's items: a name that differs from a type's only
/// in case gets its kind as a prefix (`task/fn.channel`), so pages do not
/// clash on case-insensitive file systems.
fn item_pages(m: &BuildModule) -> HashMap<(String, String), String> {
    let types: HashSet<String> = m.items.iter().filter(|it| is_type(it.kind())).map(|it| it.name().to_lowercase()).collect();
    let mut out = HashMap::new();
    for it in &m.items {
        let prefix = if !is_type(it.kind()) && types.contains(&it.name().to_lowercase()) { format!("{}.", it.kind()) } else { String::new() };
        out.insert((it.kind().to_owned(), it.name().to_owned()), format!("{}/{prefix}{}", mod_slug(&m.path), slug_name(it.name())));
    }
    out
}

fn visible_members(it: &BItem) -> Vec<&BItem> {
    it.members.iter().filter(|m| library::visible_member(it, m)).collect()
}

fn source(lib: &BuiltLibrary, file: &str, line: usize) -> Source {
    let url = lib.spec.source_url.as_ref().map(|t| {
        t.replace("{commit}", lib.spec.commit.as_deref().unwrap_or("main")).replace("{path}", file).replace("{line}", &line.to_string())
    });
    Source { file: file.to_owned(), line, url }
}

/// Assemble the libraries into one documentation set.
pub fn assemble(libs: &[BuiltLibrary]) -> DocSet {
    // Pages and ids.
    let mut pages: Vec<Vec<HashMap<(String, String), String>>> = Vec::new();
    for lib in libs {
        pages.push(lib.modules.iter().map(item_pages).collect());
    }
    // Name index per library.
    let mut resolver = Resolver { libs: HashMap::new() };
    for lib in libs {
        let key = &lib.spec.key;
        let mut idx = Index { keys: HashMap::new(), deps: lib.spec.deps.clone(), prefixes: lib.spec.prefixes.clone(), modules: lib.modules.iter().map(|m| m.path.clone()).collect() };
        // Primitive type names win over same-named modules (`string`).
        if let Some(types) = lib.modules.iter().find(|m| m.path == "types" && m.origin == model::Origin::Builtin) {
            for it in &types.items {
                idx.put(it.name().to_owned(), item_id(key, "types", it.name()));
            }
        }
        for m in &lib.modules {
            if m.path == "keywords" {
                continue;
            }
            if library::has_page(&lib.modules, &m.path) {
                idx.put(m.path.clone(), module_id(key, &m.path));
            }
            for it in &m.items {
                let id = item_id(key, &m.path, it.name());
                idx.put(format!("{}::{}", m.path, it.name()), id.clone());
                if it.kind() == "macro" {
                    idx.put(format!("{}::{}!", m.path, it.name()), id.clone());
                }
                if m.auto {
                    idx.put(it.name().to_owned(), id.clone());
                    if it.kind() == "macro" {
                        idx.put(format!("{}!", it.name()), id.clone());
                    }
                }
                for mem in visible_members(it) {
                    if matches!(mem.kind(), "field" | "associated type") {
                        continue;
                    }
                    let mid = format!("{id}::{}", mem.name());
                    for sep in ["::", "."] {
                        idx.put(format!("{}::{}{sep}{}", m.path, it.name(), mem.name()), mid.clone());
                        if m.auto {
                            idx.put(format!("{}{sep}{}", it.name(), mem.name()), mid.clone());
                        }
                    }
                }
            }
        }
        resolver.libs.insert(key.clone(), idx);
    }

    let mut out = Vec::new();
    for (li, lib) in libs.iter().enumerate() {
        let key = &lib.spec.key;
        let mut modules = Vec::new();
        for (mi, m) in lib.modules.iter().enumerate() {
            let has_page = library::has_page(&lib.modules, &m.path);
            let mid = module_id(key, &m.path);
            let mcx = Ctx { lib: key, module: &m.path, ty: None, this: &mid, params: HashSet::new() };
            let mdocs = docs::docs(&m.docs, &mut |c| resolver.resolve(c, &mcx));
            let mut items = Vec::new();
            for it in &m.items {
                let page = pages[li][mi][&(it.kind().to_owned(), it.name().to_owned())].clone();
                items.push(item(&resolver, lib, m, it, None, page));
            }
            let submodules: Vec<String> = lib
                .modules
                .iter()
                .filter(|s| s.path.strip_prefix(&format!("{}::", m.path)).is_some_and(|rest| !rest.contains("::")) && library::has_page(&lib.modules, &s.path))
                .map(|s| s.path.clone())
                .collect();
            let reexports = m
                .reexports
                .iter()
                .map(|u| {
                    let path = format!("{}::{}", u.path.join("::"), u.name);
                    let rcx = Ctx { lib: key, module: &m.path, ty: None, this: "", params: HashSet::new() };
                    Reexport { name: u.alias.clone().unwrap_or_else(|| u.name.clone()), target: resolver.resolve(&path, &rcx), path }
                })
                .collect();
            modules.push(Module {
                path: m.path.clone(),
                origin: m.origin,
                auto: m.auto,
                title: m.title.clone(),
                description: m.description.clone(),
                docs: mdocs,
                items,
                reexports,
                submodules,
                has_page,
                page: mod_slug(&m.path),
            });
        }
        out.push(Library {
            key: key.clone(),
            name: lib.spec.name.clone(),
            repo: lib.spec.repo.clone(),
            commit: lib.spec.commit.clone(),
            deps: lib.spec.deps.clone(),
            prefixes: lib.spec.prefixes.clone(),
            modules,
            out: lib.spec.out.clone(),
            base_url: lib.spec.base_url.clone(),
            vars: lib.spec.vars.clone(),
            external: lib.spec.external,
        });
    }
    link_traits(&mut out, &resolver);
    DocSet { schema_version: model::SCHEMA_VERSION, generator: env!("CARGO_PKG_VERSION").to_owned(), libraries: out }
}

fn params(resolver: &Resolver, cx: &Ctx<'_>, raw: &[crate::extract::RawParam]) -> Vec<Param> {
    raw.iter()
        .map(|p| Param {
            name: p.name.clone(),
            ty: p.ty.clone(),
            rest: p.rest,
            doc: p.doc.clone(),
            doc_linked: p.doc.as_ref().map(|d| docs::link(d, &mut |c| resolver.resolve(c, cx)).0),
        })
        .collect()
}

fn clauses(raw: &[(String, String)]) -> Vec<Clause> {
    raw.iter().map(|(k, t)| Clause { kind: k.clone(), text: t.clone() }).collect()
}

fn item(resolver: &Resolver, lib: &BuiltLibrary, m: &BuildModule, it: &BItem, parent: Option<(&BItem, &str)>, page: String) -> Item {
    let key = &lib.spec.key;
    let id = match parent {
        Some((p, _)) => format!("{}::{}", item_id(key, &m.path, p.name()), it.name()),
        None => item_id(key, &m.path, it.name()),
    };
    let (page, anchor) = match it.kind() {
        "variant" | "field" | "associated type" if parent.is_some() => {
            let prefix = match it.kind() {
                "variant" => "variant",
                "field" => "field",
                _ => "type",
            };
            (parent.unwrap().1.to_owned(), Some(format!("{prefix}-{}", it.name().to_lowercase())))
        }
        _ => (page, None),
    };
    let ty_name = match parent {
        Some((p, _)) => Some(p.name()),
        None if is_type(it.kind()) => Some(it.name()),
        None => None,
    };
    let names: HashSet<String> = it.raw.params.iter().map(|p| p.name.clone()).collect();
    let this = if anchor.is_some() { item_id(key, &m.path, parent.unwrap().0.name()) } else { id.clone() };
    let cx = Ctx { lib: key, module: &m.path, ty: ty_name, this: &this, params: names };
    let d = docs::docs(&it.raw.docs, &mut |c| resolver.resolve(c, &cx));
    let members = match parent {
        Some(_) => Vec::new(),
        None => visible_members(it)
            .into_iter()
            .map(|mem| {
                let mpage = format!("{page}/{}", slug_name(mem.name()));
                item(resolver, lib, m, mem, Some((it, &page)), mpage)
            })
            .collect(),
    };
    let overloads = it
        .overloads
        .iter()
        .map(|o| {
            let ocx = Ctx { lib: key, module: &m.path, ty: ty_name, this: &id, params: o.raw.params.iter().map(|p| p.name.clone()).collect() };
            Overload {
                signature: o.raw.signature.clone(),
                params: params(resolver, &ocx, &o.raw.params),
                returns: o.raw.returns.clone(),
                clauses: clauses(&o.raw.clauses),
                docs: if o.raw.docs.is_empty() { Docs::default() } else { docs::docs(&o.raw.docs, &mut |c| resolver.resolve(c, &ocx)) },
                source: source(lib, &o.file, o.raw.line),
            }
        })
        .collect();
    let trait_impls = it
        .trait_impls
        .iter()
        .map(|t| TraitImpl {
            trait_name: t.trait_name.clone(),
            trait_id: resolver.resolve(&strip_generics(&t.trait_name), &Ctx { lib: key, module: &m.path, ty: None, this: "", params: HashSet::new() }),
            target: t.target.clone(),
            derived: t.derived,
            source: t.at.as_ref().map(|(f, l)| source(lib, f, *l)),
        })
        .collect();
    let import = (parent.is_none() && !m.auto && !matches!(it.kind(), "primitive" | "keyword")).then(|| {
        format!("use {}::{{{}}};", m.path, it.name())
    });
    Item {
        id,
        kind: it.kind().to_owned(),
        name: it.name().to_owned(),
        module: m.path.clone(),
        parent: parent.map(|(p, _)| p.name().to_owned()),
        signature: it.raw.signature.clone(),
        generics: it.raw.generics.clone(),
        params: params(resolver, &cx, &it.raw.params),
        returns: it.raw.returns.clone(),
        clauses: clauses(&it.raw.clauses),
        invariants: it.raw.invariants.clone(),
        ty: it.raw.ty.clone(),
        value: it.raw.value.clone(),
        public: it.raw.public || parent.is_none(),
        modifiers: it.raw.modifiers.clone(),
        derives: it.raw.derives.clone(),
        stub: it.stub,
        source: source(lib, &it.file, it.raw.line),
        docs: d,
        overloads,
        members,
        trait_impls,
        implementors: Vec::new(),
        import,
        page,
        anchor,
    }
}

/// Fill in each trait's implementors from every type's trait impls.
fn link_traits(libs: &mut [Library], _resolver: &Resolver) {
    let mut found: HashMap<String, Vec<Implementor>> = HashMap::new();
    for lib in libs.iter() {
        for m in &lib.modules {
            for it in &m.items {
                for ti in &it.trait_impls {
                    if let Some(tid) = &ti.trait_id {
                        let list = found.entry(tid.clone()).or_default();
                        if !list.iter().any(|i| i.id.as_deref() == Some(&it.id)) {
                            list.push(Implementor { name: ti.target.clone(), id: Some(it.id.clone()) });
                        }
                    }
                }
            }
        }
    }
    for lib in libs.iter_mut() {
        for m in &mut lib.modules {
            for it in &mut m.items {
                if it.kind == "trait"
                    && let Some(list) = found.remove(&it.id)
                {
                    it.implementors = list;
                }
            }
        }
    }
}

/// The bare name of a written type (`Vec<T>` -> `Vec`), for templates.
pub fn bare_name(text: &str) -> &str {
    bare(text)
}

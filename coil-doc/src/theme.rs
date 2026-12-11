//! Themes: a directory (or a built-in set) of minijinja templates, a
//! `theme.toml` and `static/` files. A theme may extend another; the
//! `--templates` directory sits above the theme, so a project overrides one
//! template and keeps the rest.
//!
//! Templates a theme provides: `module.j2`, `item.j2`, optionally
//! `member.j2` (pages for methods) and `index.j2` (the root page), plus
//! whatever they include or extend.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

macro_rules! theme_files {
    ($dir:literal: $($file:literal),* $(,)?) => {
        &[$(($file, include_str!(concat!("../themes/", $dir, "/", $file)))),*]
    };
}

/// Themes compiled into `coil-doc`.
pub const BUILTIN: &[(&str, &[(&str, &str)])] = &[
    (
        "default",
        theme_files!("default": "theme.toml", "layout.j2", "macros.j2", "index.j2", "module.j2", "item.j2", "member.j2", "static/coil-doc.css", "static/coil-doc.js"),
    ),
    ("markdown", theme_files!("markdown": "theme.toml", "macros.j2", "index.j2", "module.j2", "item.j2", "member.j2")),
    ("man", theme_files!("man": "theme.toml", "macros.j2", "module.j2", "item.j2")),
];

/// Names of the built-in themes.
pub fn builtin_names() -> Vec<&'static str> {
    BUILTIN.iter().map(|(n, _)| *n).collect()
}

/// `theme.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThemeMeta {
    /// html, markdown, man: what the `docs` filter produces.
    pub format: String,
    /// Output file extension, without the dot.
    pub extension: String,
    /// relative: links between output files; absolute: `base_url` + page.
    #[serde(default = "relative")]
    pub links: String,
    /// Write `search-index.js` for the theme's search box.
    #[serde(default)]
    pub search: bool,
    /// File name patterns (without extension): `{page}` is the item's page
    /// path (`io/fs/File`), `{qualified}` its full name (`io::fs::File`),
    /// `{module}` its module.
    #[serde(default)]
    pub files: Files,
    /// Extra files rendered once from the whole set: template -> output.
    #[serde(default)]
    pub extra: Vec<Extra>,
    /// Defaults for `vars.*`, overridden by `[theme.vars]`.
    #[serde(default)]
    pub vars: BTreeMap<String, toml::Value>,
}

fn relative() -> String {
    "relative".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Files {
    #[serde(default = "module_file")]
    pub module: String,
    #[serde(default = "page_file")]
    pub item: String,
    #[serde(default = "page_file")]
    pub member: String,
    #[serde(default = "index_file")]
    pub index: String,
}

fn module_file() -> String {
    "{page}/index".into()
}
fn page_file() -> String {
    "{page}".into()
}
fn index_file() -> String {
    "index".into()
}

impl Default for Files {
    fn default() -> Self {
        Files { module: module_file(), item: page_file(), member: page_file(), index: index_file() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Extra {
    pub template: String,
    pub output: String,
}

#[derive(Debug, Clone)]
enum Layer {
    Dir(PathBuf),
    Builtin(&'static [(&'static str, &'static str)]),
}

impl Layer {
    fn read(&self, name: &str) -> Option<String> {
        match self {
            Layer::Dir(d) => std::fs::read_to_string(d.join(name)).ok(),
            Layer::Builtin(files) => files.iter().find(|(n, _)| *n == name).map(|(_, t)| (*t).to_owned()),
        }
    }

    /// Files under `static/`, relative to it.
    fn statics(&self) -> Vec<(String, Vec<u8>)> {
        match self {
            Layer::Dir(d) => {
                let mut out = Vec::new();
                collect(&d.join("static"), &d.join("static"), &mut out);
                out
            }
            Layer::Builtin(files) => files
                .iter()
                .filter_map(|(n, t)| n.strip_prefix("static/").map(|r| (r.to_owned(), t.as_bytes().to_vec())))
                .collect(),
        }
    }
}

fn collect(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect(base, &p, out);
        } else if let Ok(bytes) = std::fs::read(&p) {
            let rel = p.strip_prefix(base).unwrap_or(&p).to_string_lossy().replace('\\', "/");
            out.push((rel, bytes));
        }
    }
}

/// A theme with its parents, ready to load templates from.
#[derive(Debug, Clone)]
pub struct Theme {
    /// Lookup order: overrides first, built-in base last.
    layers: Vec<Layer>,
    pub meta: ThemeMeta,
}

impl Theme {
    /// Load `name` (a built-in theme or a directory), with `templates` (a
    /// directory of overrides) above it.
    pub fn load(name: &str, templates: Option<&Path>) -> Result<Theme, String> {
        let mut layers = Vec::new();
        if let Some(t) = templates {
            if !t.is_dir() {
                return Err(format!("templates directory not found: {}", t.display()));
            }
            layers.push(Layer::Dir(t.to_path_buf()));
        }
        // Theme chain: each `theme.toml` may say `extends = "..."`.
        let mut tables: Vec<toml::Table> = Vec::new();
        let mut next = Some(name.to_owned());
        let mut seen = Vec::new();
        while let Some(n) = next.take() {
            if seen.contains(&n) {
                return Err(format!("theme `{n}` extends itself"));
            }
            seen.push(n.clone());
            let layer = match BUILTIN.iter().find(|(b, _)| *b == n) {
                Some((_, files)) => Layer::Builtin(files),
                None => {
                    let p = PathBuf::from(&n);
                    if !p.is_dir() {
                        return Err(format!("unknown theme `{n}` (built-in: {}; or a theme directory)", builtin_names().join(", ")));
                    }
                    Layer::Dir(p)
                }
            };
            let mut table: toml::Table = match layer.read("theme.toml") {
                Some(text) => toml::from_str(&text).map_err(|e| format!("theme `{n}`: theme.toml: {e}"))?,
                None => toml::Table::new(),
            };
            if let Some(toml::Value::String(parent)) = table.remove("extends") {
                next = Some(match (&layer, BUILTIN.iter().any(|(b, _)| *b == parent)) {
                    (_, true) => parent,
                    (Layer::Dir(d), false) => d.join(&parent).to_string_lossy().into_owned(),
                    (Layer::Builtin(_), false) => parent,
                });
            }
            tables.push(table);
            layers.push(layer);
        }
        // Parents first, children override.
        let mut merged = toml::Table::new();
        for t in tables.into_iter().rev() {
            merge(&mut merged, t);
        }
        let meta: ThemeMeta = toml::Value::Table(merged).try_into().map_err(|e| format!("theme `{name}`: theme.toml: {e}"))?;
        Ok(Theme { layers, meta })
    }

    /// A template's source, from the first layer that has it.
    pub fn template(&self, name: &str) -> Option<String> {
        self.layers.iter().find_map(|l| l.read(name))
    }

    pub fn has(&self, name: &str) -> bool {
        self.template(name).is_some()
    }

    /// `static/` files of every layer; an upper layer's file wins.
    pub fn statics(&self) -> Vec<(String, Vec<u8>)> {
        let mut out: Vec<(String, Vec<u8>)> = Vec::new();
        for l in &self.layers {
            for (rel, bytes) in l.statics() {
                if !out.iter().any(|(r, _)| *r == rel) {
                    out.push((rel, bytes));
                }
            }
        }
        out
    }
}

fn merge(into: &mut toml::Table, from: toml::Table) {
    for (k, v) in from {
        match (into.get_mut(&k), v) {
            (Some(toml::Value::Table(a)), toml::Value::Table(b)) => merge(a, b),
            (_, v) => {
                into.insert(k, v);
            }
        }
    }
}

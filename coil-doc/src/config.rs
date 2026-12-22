//! `coil-doc.toml`: what to document and how (the command line covers a
//! single library; the file adds several libraries, per-library link bases
//! and theme variables).
//!
//! ```toml
//! [output]
//! dir = "target/doc"
//! format = "html"            # html, markdown, man, json
//! theme = "default"          # a built-in theme or a theme directory
//! templates = "doc/templates" # templates that override the theme's
//! css = ["doc/extra.css"]
//! title = "My project"
//! clean = true               # empty the output directory first
//!
//! [theme.vars]
//! accent = "#7c3aed"
//!
//! [[library]]
//! key = "app"
//! name = "My project"
//! root = "src"
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub output: Output,
    #[serde(default)]
    pub theme: ThemeConfig,
    #[serde(default)]
    pub library: Vec<LibraryConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub dir: Option<PathBuf>,
    pub format: Option<String>,
    pub theme: Option<String>,
    pub templates: Option<PathBuf>,
    #[serde(default)]
    pub css: Vec<PathBuf>,
    pub title: Option<String>,
    /// Empty the output directory first.
    pub clean: Option<bool>,
    /// Remove these directories (relative to `dir`) first, instead.
    #[serde(default)]
    pub clean_dirs: Vec<PathBuf>,
    /// Every declaration, documented or not.
    pub all: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThemeConfig {
    /// Values templates read as `vars.<name>` (CSS custom properties in the
    /// default theme).
    #[serde(default)]
    pub vars: BTreeMap<String, toml::Value>,
}

/// One `[[library]]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryConfig {
    pub key: String,
    pub name: Option<String>,
    /// builtin, embedded, stdlib, package, project (default project).
    pub origin: Option<String>,
    /// Module root: `root/a/b.coil` is module `a::b`.
    pub root: Option<PathBuf>,
    /// Single files (module = file stem).
    #[serde(default)]
    pub files: Vec<PathBuf>,
    /// Source paths are shown relative to this directory (default: the
    /// root's parent, the repository).
    pub repo_dir: Option<PathBuf>,
    pub repo: Option<String>,
    pub commit: Option<String>,
    /// `https://host/repo/blob/{commit}/{path}#L{line}`.
    pub source_url: Option<String>,
    /// Module intro Markdown files (`<dir>/a/b.md` for `a::b`).
    pub intros: Option<PathBuf>,
    /// Keys of libraries this one's docs may link to.
    #[serde(default)]
    pub deps: Vec<String>,
    /// Dependencies imported under a prefix: prefix = library key
    /// (`stdlib = "stdlib"` for `use stdlib::io::sync`).
    #[serde(default)]
    pub prefixes: BTreeMap<String, String>,
    /// `true`: the compiler's builtin modules embedded in coil-doc; a path:
    /// read them from that coil-lang checkout.
    pub builtins: Option<BuiltinsSetting>,
    pub all: Option<bool>,
    /// Modules in scope without a `use`.
    #[serde(default)]
    pub auto_modules: Vec<String>,
    /// Output subdirectory (default: the key, or none for a single library).
    pub out: Option<String>,
    /// URL prefix for links to this library's pages (themes with absolute
    /// links).
    pub base_url: Option<String>,
    /// Values templates read as `library.vars.<name>`.
    #[serde(default)]
    pub vars: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum BuiltinsSetting {
    On(bool),
    Checkout(PathBuf),
}

impl Config {
    /// Read `path`; relative paths in it are relative to its directory.
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new("."));
        cfg.rebase(base);
        Ok(cfg)
    }

    fn rebase(&mut self, base: &Path) {
        let fix = |p: &mut PathBuf| {
            if p.is_relative() {
                *p = base.join(&*p);
            }
        };
        if let Some(d) = &mut self.output.dir {
            fix(d);
        }
        if let Some(t) = &mut self.output.templates {
            fix(t);
        }
        for c in &mut self.output.css {
            fix(c);
        }
        if let Some(t) = &self.output.theme
            && !crate::theme::builtin_names().contains(&t.as_str())
        {
            let mut p = PathBuf::from(t);
            fix(&mut p);
            self.output.theme = Some(p.to_string_lossy().into_owned());
        }
        for lib in &mut self.library {
            for p in [&mut lib.root, &mut lib.repo_dir, &mut lib.intros].into_iter().flatten() {
                fix(p);
            }
            for f in &mut lib.files {
                fix(f);
            }
            if let Some(BuiltinsSetting::Checkout(p)) = &mut lib.builtins {
                fix(p);
            }
        }
    }
}

/// A TOML value as JSON (for templates).
pub fn to_json(v: &toml::Value) -> serde_json::Value {
    match v {
        toml::Value::String(s) => serde_json::Value::String(s.clone()),
        toml::Value::Integer(i) => serde_json::Value::from(*i),
        toml::Value::Float(f) => serde_json::Value::from(*f),
        toml::Value::Boolean(b) => serde_json::Value::Bool(*b),
        toml::Value::Datetime(d) => serde_json::Value::String(d.to_string()),
        toml::Value::Array(a) => serde_json::Value::Array(a.iter().map(to_json).collect()),
        toml::Value::Table(t) => serde_json::Value::Object(t.iter().map(|(k, v)| (k.clone(), to_json(v))).collect()),
    }
}

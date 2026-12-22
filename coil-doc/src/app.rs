//! The `coil-doc` command line (`coil doc` re-execs it).

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use crate::assemble::assemble;
use crate::config::{BuiltinsSetting, Config, LibraryConfig, to_json};
use crate::library::{self, BuiltLibrary, BuiltinSource, LibrarySpec};
use crate::markup;
use crate::model::{DocSet, Origin};
use crate::render::{RenderOptions, Renderer};
use crate::theme::{self, Theme};
use crate::{check, find};

#[derive(Parser, Debug)]
#[command(
    name = "coil-doc",
    about = "Generate documentation from `///` comments",
    args_conflicts_with_subcommands = true,
    disable_help_subcommand = true,
    after_help = "Examples:\n  \
coil doc                         HTML for ./src into target/doc\n  \
coil doc src --format markdown   Markdown pages\n  \
coil doc --format man            man pages (man3/*.3coil)\n  \
coil doc --format json -o -      the documentation model as JSON on stdout\n  \
coil doc --check                 report broken references and unparsed files\n  \
coil doc show Vec::push          read one item's docs in the terminal\n  \
coil doc search split            find items by name or summary\n\n\
A `coil-doc.toml` in the current directory (or --config FILE) configures\n\
libraries, the theme and its variables; flags override it."
)]
pub struct Cli {
    #[command(subcommand)]
    command: Option<Sub>,
    #[command(flatten)]
    build: BuildArgs,
}

#[derive(Subcommand, Debug)]
enum Sub {
    /// Show one item's documentation in the terminal
    Show(ShowArgs),
    /// Search items by name and summary
    Search(SearchArgs),
    /// List the built-in themes, or copy one to a directory to customize it
    Theme {
        /// Copy this built-in theme ...
        name: Option<String>,
        /// ... into this directory
        dir: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
enum Format {
    Html,
    Markdown,
    Man,
    Json,
}

impl Format {
    fn theme(self) -> &'static str {
        match self {
            Format::Html | Format::Json => "default",
            Format::Markdown => "markdown",
            Format::Man => "man",
        }
    }
}

#[derive(Args, Debug, Default)]
struct BuildArgs {
    /// Module roots (directories) or single `.coil` files; default `src`
    #[arg(value_name = "PATH", value_hint = clap::ValueHint::AnyPath)]
    paths: Vec<PathBuf>,
    /// Output directory (`-` with `--format json`: stdout)
    #[arg(short, long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
    out: Option<PathBuf>,
    /// Output format (default html, or the theme's)
    #[arg(short, long, value_enum)]
    format: Option<Format>,
    /// A built-in theme (`coil doc theme` lists them) or a theme directory
    #[arg(long, value_name = "NAME|DIR")]
    theme: Option<String>,
    /// Templates that override the theme's (same file names)
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
    templates: Option<PathBuf>,
    /// Extra stylesheet for HTML output (repeatable)
    #[arg(long, value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
    css: Vec<PathBuf>,
    /// Theme variable `name=value` (repeatable; `vars.name` in templates)
    #[arg(long = "var", value_name = "NAME=VALUE")]
    vars: Vec<String>,
    /// Configuration file (default: ./coil-doc.toml when it exists)
    #[arg(long, value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
    config: Option<PathBuf>,
    /// Title of the documentation (default: the library name)
    #[arg(long)]
    title: Option<String>,
    /// Library name (default: the current directory's name)
    #[arg(long)]
    name: Option<String>,
    /// Also document the compiler's builtin modules, primitive types and
    /// keywords (from this binary, or from a coil-lang checkout at DIR)
    #[arg(long, value_name = "DIR", num_args = 0..=1, default_missing_value = "")]
    builtins: Option<String>,
    /// Document every declaration, not only documented ones
    #[arg(long)]
    all: bool,
    /// Link each item to its source: `https://host/repo/blob/{commit}/{path}#L{line}`
    #[arg(long, value_name = "URL")]
    source_url: Option<String>,
    /// Commit for `{commit}` in --source-url
    #[arg(long)]
    commit: Option<String>,
    /// Empty the output directory first
    #[arg(long)]
    clean: bool,
    /// Check only: files that do not parse and `a::b` references in docs
    /// that name nothing; exit 1 when there are any
    #[arg(long)]
    check: bool,
    /// A dependency's module root, `[NAME=]DIR` (repeatable): documented
    /// alongside, after the builtins and the roots before it, and linked
    /// from the documentation of the PATHs
    #[arg(long = "root", value_name = "[NAME=]DIR", value_hint = clap::ValueHint::DirPath)]
    roots: Vec<String>,
    /// A dependency imported under a prefix, `[FROM/]NAME:PREFIX`
    /// (repeatable): the library NAME (a `--root NAME=DIR`) as FROM's docs
    /// name it (`use PREFIX::io::sync`); FROM is a `--root` name, or the
    /// project when left out
    #[arg(long = "dep", value_name = "[FROM/]NAME:PREFIX")]
    deps: Vec<String>,
    /// Open the HTML index in a browser afterwards
    #[arg(long)]
    open: bool,
    /// Print only errors
    #[arg(short, long)]
    quiet: bool,
}

#[derive(Args, Debug)]
struct ShowArgs {
    /// `Vec`, `Vec::push`, `io::fs::read_file`, `json::Json`, a keyword
    name: String,
    /// Module roots of the project and its dependencies, `[NAME=]DIR`
    /// (repeatable)
    #[arg(long = "root", value_name = "[NAME=]DIR", value_hint = clap::ValueHint::DirPath)]
    roots: Vec<String>,
    /// A dependency the project imports under a prefix, `NAME:PREFIX`
    /// (repeatable): `PREFIX::io::sync::println` names an item of NAME
    #[arg(long = "dep", value_name = "NAME:PREFIX")]
    deps: Vec<String>,
    /// Leave out the compiler's builtin modules
    #[arg(long)]
    no_builtins: bool,
    /// Print Markdown instead of formatted text
    #[arg(long)]
    markdown: bool,
    /// Do not page the output
    #[arg(long)]
    no_pager: bool,
    /// Color: auto (a terminal without NO_COLOR), always or never
    #[arg(long, value_name = "WHEN", default_value = "auto")]
    color: String,
}

#[derive(Args, Debug)]
struct SearchArgs {
    /// Words to look for in names and summaries
    query: Vec<String>,
    /// Module roots of the project and its dependencies, `[NAME=]DIR`
    /// (repeatable)
    #[arg(long = "root", value_name = "[NAME=]DIR", value_hint = clap::ValueHint::DirPath)]
    roots: Vec<String>,
    /// A dependency the project imports under a prefix, `NAME:PREFIX`
    /// (repeatable): `PREFIX::io::sync::println` names an item of NAME
    #[arg(long = "dep", value_name = "NAME:PREFIX")]
    deps: Vec<String>,
    /// Leave out the compiler's builtin modules
    #[arg(long)]
    no_builtins: bool,
    /// Most results to print
    #[arg(long, default_value_t = 30)]
    limit: usize,
}

/// The command definition (for `--completion-spec`).
pub fn command() -> clap::Command {
    let mut c = Cli::command();
    c.set_bin_name("coil-doc");
    c
}

/// Run with `args` (argv, program name first); the exit code.
pub fn run(args: &[String]) -> i32 {
    let cli = match command().try_get_matches_from(args) {
        Ok(m) => match Cli::from_arg_matches(&m) {
            Ok(c) => c,
            Err(e) => return report(e),
        },
        Err(e) => return report(e),
    };
    let result = match cli.command {
        Some(Sub::Show(a)) => show(a),
        Some(Sub::Search(a)) => search(a),
        Some(Sub::Theme { name, dir }) => theme_cmd(name, dir),
        None => build(cli.build),
    };
    match result {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("coil doc: {msg}");
            1
        }
    }
}

fn report(e: clap::Error) -> i32 {
    let _ = e.print();
    if matches!(e.kind(), clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion) { 0 } else { 2 }
}

fn theme_cmd(name: Option<String>, dir: Option<PathBuf>) -> Result<i32, String> {
    let Some(name) = name else {
        for (n, files) in theme::BUILTIN {
            let meta = files.iter().find(|(f, _)| *f == "theme.toml").map(|(_, t)| *t).unwrap_or("");
            let about = meta.lines().take_while(|l| l.starts_with('#')).map(|l| l.trim_start_matches('#').trim()).collect::<Vec<_>>().join(" ");
            println!("{n:10} {about}");
        }
        return Ok(0);
    };
    let Some((_, files)) = theme::BUILTIN.iter().find(|(n, _)| *n == name) else {
        return Err(format!("no built-in theme `{name}` (built-in: {})", theme::builtin_names().join(", ")));
    };
    let dir = dir.unwrap_or_else(|| PathBuf::from(&name));
    for (f, text) in *files {
        let p = dir.join(f);
        if p.exists() {
            return Err(format!("{} exists; not overwriting", p.display()));
        }
        std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(&p, text).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    println!("copied theme `{name}` to {} (use it with --theme {})", dir.display(), dir.display());
    Ok(0)
}

fn dir_name() -> String {
    std::env::current_dir().ok().and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_else(|| "docs".into())
}

fn key_of(name: &str) -> String {
    let k: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let k = k.trim_matches('-').to_owned();
    if k.is_empty() { "lib".into() } else { k }
}

fn builtin_source(setting: &BuiltinsSetting) -> Option<BuiltinSource> {
    match setting {
        BuiltinsSetting::On(false) => None,
        BuiltinsSetting::On(true) => Some(BuiltinSource::Embedded),
        BuiltinsSetting::Checkout(p) if p.as_os_str().is_empty() => Some(BuiltinSource::Embedded),
        BuiltinsSetting::Checkout(p) => Some(BuiltinSource::Checkout(p.clone())),
    }
}

/// A `[[library]]` (or the command line's one library) as a spec.
fn spec_of(c: &LibraryConfig, single: bool, all: bool) -> Result<LibrarySpec, String> {
    let origin = match &c.origin {
        Some(o) => Origin::parse(o).ok_or_else(|| format!("library `{}`: unknown origin `{o}`", c.key))?,
        None if c.builtins.as_ref().is_some_and(|b| builtin_source(b).is_some()) && c.root.is_none() => Origin::Builtin,
        None => Origin::Project,
    };
    let repo_dir = c
        .repo_dir
        .clone()
        .or_else(|| c.root.as_ref().map(|r| r.parent().map(Path::to_path_buf).unwrap_or_default()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    Ok(LibrarySpec {
        key: c.key.clone(),
        name: c.name.clone().unwrap_or_else(|| c.key.clone()),
        origin,
        repo: c.repo.clone(),
        commit: c.commit.clone().or_else(|| git_head(&repo_dir)),
        root: c.root.clone(),
        files: c.files.clone(),
        repo_dir,
        source_url: c.source_url.clone(),
        intros: c.intros.clone(),
        deps: c.deps.clone(),
        prefixes: c.prefixes.clone(),
        builtins: c.builtins.as_ref().and_then(builtin_source),
        all: c.all.unwrap_or(all),
        auto_modules: c.auto_modules.clone(),
        out: c.out.clone().unwrap_or_else(|| if single { String::new() } else { c.key.clone() }),
        base_url: c.base_url.clone().unwrap_or_default(),
        vars: c.vars.iter().map(|(k, v)| (k.clone(), to_json(v))).collect(),
        external: false,
    })
}

/// The commit checked out in `dir`, when it is a git work tree.
fn git_head(dir: &Path) -> Option<String> {
    if dir.as_os_str().is_empty() || !dir.join(".git").exists() {
        return None;
    }
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(["rev-parse", "HEAD"]).stderr(std::process::Stdio::null()).output().ok()?;
    let head = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !head.is_empty()).then_some(head)
}

/// Build every library; parse errors are kept on each library.
pub fn build_libraries(specs: Vec<LibrarySpec>) -> Result<Vec<BuiltLibrary>, String> {
    specs.into_iter().map(library::build).collect()
}

/// The config file named by `--config`, or `./coil-doc.toml`.
fn load_config(path: Option<&Path>) -> Result<Config, String> {
    match path {
        Some(p) => Config::load(p),
        None if Path::new("coil-doc.toml").is_file() => Config::load(Path::new("coil-doc.toml")),
        None => Ok(Config::default()),
    }
}

fn build(a: BuildArgs) -> Result<i32, String> {
    let cfg = load_config(a.config.as_deref())?;
    let all = a.all || cfg.output.all.unwrap_or(false);
    // Libraries: the config's, or one from the command line.
    let mut libs: Vec<LibraryConfig> = cfg.library.clone();
    if libs.is_empty() || !a.paths.is_empty() {
        let name = a.name.clone().unwrap_or_else(dir_name);
        let mut lib = LibraryConfig { key: key_of(&name), name: Some(name), ..LibraryConfig::default() };
        let mut paths = a.paths.clone();
        // `--builtins` alone documents the builtins; with dependency roots
        // it is a project build that links to them.
        if paths.is_empty() && (a.builtins.is_none() || !a.roots.is_empty()) {
            if Path::new("src").is_dir() {
                paths.push(PathBuf::from("src"));
            } else {
                return Err("nothing to document: give a module root or `.coil` files (no ./src here)".into());
            }
        }
        for p in paths {
            if p.is_dir() {
                if lib.root.is_some() {
                    return Err("give one module root (a directory); use coil-doc.toml for more libraries".into());
                }
                lib.root = Some(p);
            } else if p.is_file() {
                lib.files.push(p);
            } else {
                return Err(format!("not found: {}", p.display()));
            }
        }
        if let Some(b) = &a.builtins {
            lib.builtins = Some(BuiltinsSetting::Checkout(PathBuf::from(b)));
        }
        lib.source_url = a.source_url.clone();
        lib.commit = a.commit.clone();
        libs = vec![];
        if !a.roots.is_empty() {
            // The project first (it heads the index), then what it links to:
            // the builtins as a library of their own, then each root.
            if let Some(b) = lib.builtins.take() {
                lib.deps.push("lang".into());
                libs.push(LibraryConfig { key: "lang".into(), name: Some("Coil".into()), builtins: Some(b), ..LibraryConfig::default() });
            }
            let mut taken = vec![lib.key.clone(), "lang".to_owned()];
            for (i, r) in a.roots.iter().enumerate() {
                let mut c = root_library(r, i, &taken)?;
                c.deps = lib.deps.clone();
                lib.deps.push(c.key.clone());
                taken.push(c.key.clone());
                libs.push(c);
            }
        }
        libs.insert(0, lib);
        apply_deps(&mut libs, &a.deps)?;
    }
    let single = libs.len() == 1;
    let specs = libs.iter().map(|c| spec_of(c, single, all)).collect::<Result<Vec<_>, _>>()?;
    let built = build_libraries(specs)?;
    let set = assemble(&built);

    if a.check {
        let problems = check::check(&built, &set);
        for p in &problems {
            eprintln!("{p}");
        }
        if !a.quiet {
            eprintln!("coil doc: {} problem(s)", problems.len());
        }
        return Ok(if problems.is_empty() { 0 } else { 1 });
    }
    for lib in &built {
        for (file, msg) in &lib.errors {
            eprintln!("warning: {file} does not parse, skipped: {msg}");
        }
    }

    let format = a.format.or_else(|| cfg.output.format.as_deref().and_then(|f| Format::from_str(f, true).ok()));
    let out = a.out.clone().or(cfg.output.dir.clone()).unwrap_or_else(|| PathBuf::from("target/doc"));
    if format == Some(Format::Json) {
        let json = serde_json::to_string_pretty(&set).map_err(|e| e.to_string())?;
        if out.as_os_str() == "-" {
            println!("{json}");
        } else {
            std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
            let f = out.join("docs.json");
            std::fs::write(&f, json + "\n").map_err(|e| format!("{}: {e}", f.display()))?;
            if !a.quiet {
                println!("wrote {}", f.display());
            }
        }
        return Ok(0);
    }
    let theme_name = a.theme.clone().or(cfg.output.theme.clone()).unwrap_or_else(|| format.unwrap_or(Format::Html).theme().to_owned());
    let templates = a.templates.clone().or(cfg.output.templates.clone());
    let theme = Theme::load(&theme_name, templates.as_deref())?;
    let mut vars = serde_json::Map::new();
    for (k, v) in &cfg.theme.vars {
        vars.insert(k.clone(), to_json(v));
    }
    for kv in &a.vars {
        let (k, v) = kv.split_once('=').ok_or_else(|| format!("--var {kv}: expected NAME=VALUE"))?;
        vars.insert(k.to_owned(), serde_json::Value::String(v.to_owned()));
    }
    let mut css = cfg.output.css.clone();
    css.extend(a.css.iter().cloned());
    let opts = RenderOptions { out: out.clone(), vars, css, title: a.title.clone().or(cfg.output.title.clone()) };
    if a.clean || cfg.output.clean.unwrap_or(false) {
        clean(&out)?;
    }
    for d in &cfg.output.clean_dirs {
        clean(&out.join(d))?;
    }
    let renderer = Renderer::new(&set, theme.clone(), &opts)?;
    let written = renderer.write_all(&set, &opts)?;
    if !a.quiet {
        let pages = written.iter().filter(|p| p.extension().is_some_and(|e| e == theme.meta.extension.as_str())).count();
        println!("wrote {pages} page(s) to {}", out.display());
    }
    if a.open {
        let index = out.join(format!("{}.{}", theme.meta.files.index, theme.meta.extension));
        open(&index);
    }
    Ok(0)
}

/// Remove `out`, refusing paths that are clearly not an output directory.
fn clean(out: &Path) -> Result<(), String> {
    let abs = std::fs::canonicalize(out).unwrap_or_else(|_| out.to_path_buf());
    let cwd = std::env::current_dir().ok().and_then(|d| std::fs::canonicalize(d).ok());
    if abs.parent().is_none() || Some(&abs) == cwd.as_ref() || std::env::home_dir().is_some_and(|h| h == abs) {
        return Err(format!("refusing to clean {}", out.display()));
    }
    if out.exists() {
        std::fs::remove_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    }
    Ok(())
}

fn open(path: &Path) {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    if let Err(e) = std::process::Command::new(cmd).arg(path).spawn() {
        eprintln!("coil doc: could not open {}: {e}", path.display());
    }
}

/// A library for `--root [NAME=]DIR`; the name defaults to the directory
/// that holds the root (the repository or package), and the key avoids
/// `taken`.
/// `[FROM/]NAME:PREFIX`: (FROM, NAME, PREFIX), FROM empty for the project.
fn parse_dep(spec: &str) -> Result<(String, String, String), String> {
    let (from, rest) = match spec.split_once('/') {
        Some((f, r)) => (f.to_owned(), r),
        None => (String::new(), spec),
    };
    let Some((name, prefix)) = rest.split_once(':') else {
        return Err(format!("--dep {spec}: expected [FROM/]NAME:PREFIX"));
    };
    let ident = |s: &str| {
        s.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if name.is_empty() || !ident(prefix) {
        return Err(format!("--dep {spec}: expected [FROM/]NAME:PREFIX, the prefix one identifier"));
    }
    Ok((from, name.to_owned(), prefix.to_owned()))
}

/// The key of the library named `name` (`--root NAME=DIR`, or its key).
fn library_key(libs: &[LibraryConfig], name: &str) -> Option<String> {
    libs.iter().find(|l| l.name.as_deref() == Some(name) || l.key == name || l.key == key_of(name)).map(|l| l.key.clone())
}

/// Record each `--dep` prefix on the library that imports it (the first,
/// the project, when it names none).
fn apply_deps(libs: &mut [LibraryConfig], deps: &[String]) -> Result<(), String> {
    for spec in deps {
        let (from, name, prefix) = parse_dep(spec)?;
        let dep = library_key(libs, &name).ok_or_else(|| format!("--dep {spec}: no --root library named `{name}`"))?;
        let at = if from.is_empty() {
            0
        } else {
            let key = library_key(libs, &from).ok_or_else(|| format!("--dep {spec}: no --root library named `{from}`"))?;
            libs.iter().position(|l| l.key == key).unwrap_or(0)
        };
        let lib = &mut libs[at];
        if !lib.deps.contains(&dep) {
            lib.deps.push(dep.clone());
        }
        lib.prefixes.insert(prefix, dep);
    }
    Ok(())
}

/// [`find::find`], where a name may start with the prefix the project
/// imports a library under (`--dep NAME:PREFIX`): then only that library's
/// items answer to the rest.
fn find_prefixed(set: &DocSet, name: &str, deps: &[String]) -> Result<Vec<String>, String> {
    for spec in deps {
        let (from, lib, prefix) = parse_dep(spec)?;
        // Only the project's prefixes name things in a query.
        if !from.is_empty() {
            continue;
        }
        let Some(rest) = name.trim().strip_prefix(&format!("{prefix}::")) else {
            continue;
        };
        let Some(key) = set.libraries.iter().find(|l| l.name == lib || l.key == lib || l.key == key_of(&lib)).map(|l| l.key.clone()) else {
            continue;
        };
        let mine = format!("{key}/");
        return Ok(find::find(set, rest).into_iter().filter(|id| id.starts_with(&mine)).collect());
    }
    Ok(find::find(set, name))
}

fn root_library(arg: &str, i: usize, taken: &[String]) -> Result<LibraryConfig, String> {
    let (name, dir) = match arg.split_once('=') {
        Some((n, d)) if !n.is_empty() && !n.contains(['/', '\\']) => (Some(n.to_owned()), PathBuf::from(d)),
        _ => (None, PathBuf::from(arg)),
    };
    if !dir.is_dir() {
        return Err(format!("not a directory: {}", dir.display()));
    }
    let name = name.unwrap_or_else(|| {
        dir.canonicalize().ok().and_then(|p| p.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned())).unwrap_or_else(|| format!("root{i}"))
    });
    let mut key = key_of(&name);
    if taken.contains(&key) {
        key = format!("{key}-{i}");
    }
    Ok(LibraryConfig { key, name: Some(name), root: Some(dir), ..LibraryConfig::default() })
}

/// The builtins plus one library per root, every one linking to the
/// builtins and the roots before it.
fn lookup_set(roots: &[String], builtins: bool) -> Result<DocSet, String> {
    let mut specs = Vec::new();
    let mut keys = Vec::new();
    if builtins {
        let c = LibraryConfig { key: "lang".into(), name: Some("Coil".into()), builtins: Some(BuiltinsSetting::On(true)), ..LibraryConfig::default() };
        specs.push(spec_of(&c, false, false)?);
        keys.push("lang".to_owned());
    }
    for (i, r) in roots.iter().enumerate() {
        let mut c = root_library(r, i, &keys)?;
        c.deps = keys.clone();
        keys.push(c.key.clone());
        specs.push(spec_of(&c, false, false)?);
    }
    if specs.is_empty() {
        return Err("nothing to search: give --root or keep the builtins".into());
    }
    Ok(assemble(&build_libraries(specs)?))
}

fn show(a: ShowArgs) -> Result<i32, String> {
    let set = lookup_set(&a.roots, !a.no_builtins)?;
    let ids = find_prefixed(&set, &a.name, &a.deps)?;
    let id = match ids.as_slice() {
        [] => {
            let near = find::search(&set, &a.name, 8);
            let mut msg = format!("nothing named `{}`", a.name);
            if !near.is_empty() {
                msg.push_str("; did you mean:");
                for h in near {
                    msg.push_str(&format!("\n  {}", h.label));
                }
            }
            return Err(msg);
        }
        [one] => one.clone(),
        many => {
            eprintln!("`{}` names more than one item:", a.name);
            for id in many {
                eprintln!("  {}", find::label(&set, id));
            }
            return Ok(1);
        }
    };
    let theme = Theme::load("markdown", None)?;
    let opts = RenderOptions { out: PathBuf::new(), vars: Default::default(), css: Vec::new(), title: None };
    let renderer = Renderer::new(&set, theme, &opts)?;
    let page = renderer.page_of(&set, &id).ok_or_else(|| format!("no page for {id}"))?;
    let md = renderer.render(&page)?;
    let tty = std::io::stdout().is_terminal();
    let color = match a.color.as_str() {
        "always" => true,
        "never" => false,
        _ => tty && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
    };
    let text = if a.markdown { md } else { markup::to_ansi(&md, markup::Style { color, width: terminal_width().min(100) }) };
    page_out(&text, tty && !a.no_pager);
    Ok(0)
}

fn terminal_width() -> usize {
    std::env::var("COLUMNS").ok().and_then(|c| c.parse().ok()).unwrap_or(80)
}

/// Print through `$PAGER` (default `less -R`) when it is longer than the
/// screen and stdout is a terminal.
fn page_out(text: &str, pager: bool) {
    let rows: usize = std::env::var("LINES").ok().and_then(|c| c.parse().ok()).unwrap_or(40);
    if pager && text.lines().count() > rows {
        let spec = std::env::var("PAGER").ok().filter(|p| !p.trim().is_empty()).unwrap_or_else(|| "less -R".into());
        let mut parts = spec.split_whitespace();
        if let Some(prog) = parts.next() {
            let mut cmd = std::process::Command::new(prog);
            cmd.args(parts).stdin(std::process::Stdio::piped());
            if prog == "less" && std::env::var_os("LESS").is_none() {
                cmd.env("LESS", "FRX");
            }
            if let Ok(mut child) = cmd.spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                let _ = child.wait();
                return;
            }
        }
    }
    print!("{text}");
}

fn search(a: SearchArgs) -> Result<i32, String> {
    let set = lookup_set(&a.roots, !a.no_builtins)?;
    let q = a.query.join(" ");
    let hits = find::search(&set, &q, a.limit);
    if hits.is_empty() {
        eprintln!("nothing matches `{q}`");
        return Ok(1);
    }
    let w = hits.iter().map(|h| h.label.len()).max().unwrap_or(0).min(40);
    for h in hits {
        println!("{:w$}  {:14} {}", h.label, h.kind, h.summary);
    }
    Ok(0)
}

#[cfg(test)]
#[path = "app.tests.rs"]
mod tests;

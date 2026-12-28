//! Dependency packages and their namespace prefixes (`--package`, `--dep`).
//!
//! Without `--package` every `--root` is one global namespace: a module is
//! named by its path under the root that holds it, and any file can import
//! any module. With `--package NAME=DIR`, DIR is a module root of package
//! NAME instead, and each package resolves `use` through its own view:
//!
//! - its own modules, unprefixed;
//! - the packages it depends on (`--dep FROM/NAME[:PREFIX]`), unprefixed or
//!   under the prefix it chose (`use PREFIX::io::sync` names `io::sync` of
//!   NAME);
//! - a package also sees, unprefixed, every package it does not declare (a
//!   library that never listed the stdlib still finds it).
//!
//! A package seen unprefixed also answers to its own name: `use
//! greet::hello` is module `hello` of package `greet`, unless a module of
//! that path exists.
//!
//! The project (the `--root` directories) sees only its own modules and the
//! packages it declares (`--dep NAME[:PREFIX]`), so a library's dependencies
//! do not leak into it, and its prefixes do not leak into the libraries.
//!
//! The compiler names a module once, whoever imports it: a package the
//! project imports under a prefix has its modules named with that prefix
//! (`stdlib::io::sync`), every other package's modules keep their path. The
//! pipeline rewrites each `use` to that name when it parses a file
//! ([`Packages::canonical_use`]), so the checker and every later stage see
//! one module, and a type from it is the same type in every package. Two
//! modules that would get one name are an error that asks for a prefix, and
//! so is an unprefixed module that two declared packages provide.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::module_roots::{namespace_of_in_roots, resolve_mod_in_roots, resolve_use_in_roots};

/// One dependency edge: the package, and the prefix its user imports it under.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Dep {
    package: usize,
    prefix: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Package {
    name: String,
    dirs: Vec<PathBuf>,
    deps: Vec<Dep>,
    /// The prefix the project imports this package under: the first
    /// segments of every module name in it.
    canon: Option<String>,
}

/// The packages of a build and who imports whom, under which prefix.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Packages {
    packages: Vec<Package>,
    /// The project's own dependencies.
    project: Vec<Dep>,
}

/// Who a file belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    Project,
    Package(usize),
}

/// What [`Packages::canonical_use`] decided for one `use`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UseOutcome {
    /// The path already names the module (or no package has it: the
    /// pipeline reports it as not found).
    Keep,
    /// Import these segments instead.
    Rewrite(Vec<String>),
    /// The import is wrong: the message, and a hint.
    Error(String, Option<String>),
}

static CLI_PACKAGES: OnceLock<Arc<Packages>> = OnceLock::new();

/// Install the packages of this process (from `--package` / `--dep`); every
/// [`crate::Pipeline`] made later uses them. Once per process.
pub fn install_cli_packages(packages: Packages) {
    let _ = CLI_PACKAGES.set(Arc::new(packages));
}

/// The packages [`install_cli_packages`] installed, if any.
pub(crate) fn cli_packages() -> Option<Arc<Packages>> {
    CLI_PACKAGES.get().cloned()
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl Packages {
    /// Parse `--package NAME=DIR` and `--dep [FROM/]NAME[:PREFIX]` values.
    /// A relative DIR is taken from `cwd`. A package may have more than one
    /// DIR.
    pub fn parse(packages: &[String], deps: &[String], cwd: &Path) -> Result<Self, String> {
        let mut out = Packages::default();
        for spec in packages {
            let Some((name, dir)) = spec.split_once('=') else {
                return Err(format!("`--package {spec}`: expected NAME=DIR"));
            };
            if !is_ident(name) {
                return Err(format!("`--package {spec}`: `{name}` is not a package name"));
            }
            if dir.is_empty() {
                return Err(format!("`--package {spec}`: the directory is missing"));
            }
            let dir = cwd.join(dir);
            match out.packages.iter_mut().find(|p| p.name == name) {
                Some(p) => {
                    if !p.dirs.contains(&dir) {
                        p.dirs.push(dir);
                    }
                }
                None => out.packages.push(Package { name: name.to_string(), dirs: vec![dir], deps: Vec::new(), canon: None }),
            }
        }
        for spec in deps {
            let (from, rest) = match spec.split_once('/') {
                Some((from, rest)) => (Some(from), rest),
                None => (None, spec.as_str()),
            };
            let (name, prefix) = match rest.split_once(':') {
                Some((name, prefix)) => (name, Some(prefix)),
                None => (rest, None),
            };
            if let Some(prefix) = prefix
                && !is_ident(prefix)
            {
                return Err(format!("`--dep {spec}`: `{prefix}` is not a valid prefix (one identifier)"));
            }
            let find = |n: &str| {
                out.packages
                    .iter()
                    .position(|p| p.name == n)
                    .ok_or_else(|| format!("`--dep {spec}`: no `--package {n}=DIR`"))
            };
            let package = find(name)?;
            let owner = match from {
                Some(from) => Some(find(from)?),
                None => None,
            };
            if owner == Some(package) {
                return Err(format!("`--dep {spec}`: a package does not depend on itself"));
            }
            let dep = Dep { package, prefix: prefix.map(str::to_string) };
            let list = match owner {
                Some(i) => &out.packages[i].deps,
                None => &out.project,
            };
            if let Some(old) = list.iter().find(|d| d.package == package) {
                if *old == dep {
                    continue;
                }
                return Err(format!("`--dep {spec}`: `{name}` is already a dependency there"));
            }
            if let Some(p) = &dep.prefix
                && let Some(old) = list.iter().find(|d| d.prefix.as_ref() == Some(p))
            {
                let other = &out.packages[old.package].name;
                return Err(format!("`--dep {spec}`: the prefix `{p}` already names package `{other}`"));
            }
            match owner {
                Some(i) => out.packages[i].deps.push(dep),
                None => out.project.push(dep),
            }
        }
        for d in out.project.clone() {
            out.packages[d.package].canon = d.prefix;
        }
        Ok(out)
    }

    /// True when no package was declared (the roots are one namespace).
    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }

    /// True when module names start with `first` because the project
    /// imports a package under that prefix.
    pub fn is_prefix(&self, first: &str) -> bool {
        self.packages.iter().any(|p| p.canon.as_deref() == Some(first))
    }

    /// Whether `file` is in no package directory.
    pub(crate) fn is_project_file(&self, file: &Path) -> bool {
        self.owner(file) == Owner::Project
    }

    /// The package `file` is in: the one whose directory holds it most
    /// closely. Files in no package directory are the project's.
    fn owner(&self, file: &Path) -> Owner {
        self.packages
            .iter()
            .enumerate()
            .flat_map(|(i, p)| p.dirs.iter().map(move |d| (i, d)))
            .filter(|(_, d)| file.starts_with(d))
            .max_by_key(|(_, d)| d.components().count())
            .map_or(Owner::Project, |(i, _)| Owner::Package(i))
    }

    fn deps(&self, owner: Owner) -> &[Dep] {
        match owner {
            Owner::Project => &self.project,
            Owner::Package(i) => &self.packages[i].deps,
        }
    }

    /// The module file `segments` names in package `i` (its last segment an
    /// item of the module or the module itself, as `use` reads it).
    fn find_in(&self, i: usize, project_root: &Path, segments: &[String]) -> Option<PathBuf> {
        find_in_dirs(&self.packages[i].dirs, project_root, segments)
    }

    /// The package `segments` starts with the name of, when the rest is a
    /// module of it.
    fn named(&self, project_root: &Path, segments: &[String]) -> Option<usize> {
        let (first, rest) = segments.split_first()?;
        let i = self.packages.iter().position(|p| p.name == *first)?;
        self.find_in(i, project_root, rest).map(|_| i)
    }

    fn canon_segments(&self, i: usize) -> Vec<String> {
        self.packages[i].canon.iter().cloned().collect()
    }

    /// The module path of `file`: its path under its package's directory,
    /// after the package's prefix, or its path under the project's roots.
    pub fn namespace_of(&self, roots: &[PathBuf], project_root: &Path, file: &Path) -> Option<String> {
        match self.owner(file) {
            Owner::Project => namespace_of_in_roots(roots, project_root, file),
            Owner::Package(i) => {
                let p = &self.packages[i];
                let rel = namespace_of_in_roots(&p.dirs, project_root, file)?;
                Some(match &p.canon {
                    Some(prefix) => format!("{prefix}::{rel}"),
                    None => rel,
                })
            }
        }
    }

    /// The file of the module a rewritten (canonical) `use` names. A path
    /// that starts with a package's prefix is that package's; anything else
    /// is the project's, else the first unprefixed package's that has it.
    pub fn resolve(&self, roots: &[PathBuf], project_root: &Path, segments: &[String]) -> Option<PathBuf> {
        for (i, p) in self.packages.iter().enumerate() {
            if let Some(prefix) = &p.canon
                && segments.len() > 1
                && segments[0] == *prefix
            {
                return self.find_in(i, project_root, &segments[1..]);
            }
        }
        find_in_dirs(roots, project_root, segments).or_else(|| {
            self.packages
                .iter()
                .enumerate()
                .filter(|(_, p)| p.canon.is_none())
                .find_map(|(i, _)| self.find_in(i, project_root, segments))
        })
    }

    /// `mod name;` in `file`: a file of the same package.
    pub fn resolve_mod(&self, roots: &[PathBuf], project_root: &Path, file: &Path, name: &str) -> Option<PathBuf> {
        match self.owner(file) {
            Owner::Project => resolve_mod_in_roots(roots, project_root, name),
            Owner::Package(i) => resolve_mod_in_roots(&self.packages[i].dirs, project_root, name),
        }
    }

    /// The module name a `use` of `segments` (as written in `file`) imports.
    /// See the module docs.
    pub fn canonical_use(
        &self,
        roots: &[PathBuf],
        project_root: &Path,
        file: &Path,
        segments: &[String],
    ) -> UseOutcome {
        let Some(first) = segments.first() else {
            return UseOutcome::Keep;
        };
        let owner = self.owner(file);
        let deps = self.deps(owner);
        let written = segments.join("::");
        // `use PREFIX::…`: the package imported under that prefix.
        if let Some(dep) = deps.iter().find(|d| d.prefix.as_deref() == Some(first.as_str())) {
            let name = &self.packages[dep.package].name;
            if segments.len() == 1 {
                return UseOutcome::Error(
                    format!("`{first}` is the prefix of package `{name}`, not a module"),
                    Some(format!("import a module of it, such as `use {first}::<module>`")),
                );
            }
            return self.target(roots, project_root, dep.package, &segments[1..]);
        }
        // The file's own package first, then the project's own modules.
        match owner {
            Owner::Package(i) => {
                if self.find_in(i, project_root, segments).is_some() {
                    return self.target(roots, project_root, i, segments);
                }
            }
            Owner::Project => {
                if find_in_dirs(roots, project_root, segments).is_some() {
                    return UseOutcome::Keep;
                }
            }
        }
        // Unprefixed dependencies: exactly one may provide the module.
        let unprefixed = |list: Vec<usize>| -> Result<Option<usize>, UseOutcome> {
            let found: Vec<usize> =
                list.into_iter().filter(|&i| self.find_in(i, project_root, segments).is_some()).collect();
            match found.as_slice() {
                [] => Ok(None),
                [one] => Ok(Some(*one)),
                many => {
                    let names: Vec<String> = many.iter().map(|&i| format!("`{}`", self.packages[i].name)).collect();
                    Err(UseOutcome::Error(
                        format!("`{written}` is provided by more than one package: {}", names.join(", ")),
                        Some("give all but one of them a prefix (`prefix = \"…\"` on the dependency in coil.toml)".into()),
                    ))
                }
            }
        };
        let declared: Vec<usize> = deps.iter().filter(|d| d.prefix.is_none()).map(|d| d.package).collect();
        match unprefixed(declared.clone()) {
            Err(e) => return e,
            Ok(Some(i)) => return self.target(roots, project_root, i, segments),
            Ok(None) => {}
        }
        // `use NAME::…`: a module of the package called NAME.
        let named = self.named(project_root, segments);
        if let Some(i) = named
            && declared.contains(&i)
        {
            return self.target(roots, project_root, i, &segments[1..]);
        }
        if let Owner::Package(me) = owner {
            // A package also sees the packages it does not declare.
            let undeclared: Vec<usize> = (0..self.packages.len())
                .filter(|&i| i != me && !deps.iter().any(|d| d.package == i))
                .collect();
            match unprefixed(undeclared) {
                Err(e) => return e,
                Ok(Some(i)) => return self.target(roots, project_root, i, segments),
                Ok(None) => {}
            }
            if let Some(i) = named
                && (i == me || !deps.iter().any(|d| d.package == i))
            {
                return self.target(roots, project_root, i, &segments[1..]);
            }
            return UseOutcome::Keep;
        }
        // The project: say where the module is when it is not visible.
        let holds = |i: usize| self.find_in(i, project_root, segments).is_some();
        if let Some((dep, prefix)) = deps
            .iter()
            .filter_map(|d| d.prefix.as_deref().map(|p| (d, p)))
            .find(|(d, _)| holds(d.package) || named == Some(d.package))
        {
            let module = if holds(dep.package) { written.clone() } else { segments[1..].join("::") };
            return UseOutcome::Error(
                format!("`{written}` is in package `{}`, which this project imports under the prefix `{prefix}`", self.packages[dep.package].name),
                Some(format!("write `use {prefix}::{module}`")),
            );
        }
        if let Some(i) = (0..self.packages.len()).find(|&i| holds(i)).or(named) {
            let name = &self.packages[i].name;
            return UseOutcome::Error(
                format!("`{written}` is in package `{name}`, which is not a dependency of this project"),
                Some(format!("add `{name}` to [dependencies] in coil.toml")),
            );
        }
        UseOutcome::Keep
    }

    /// The module name `segments`, written in `file`, has in the build when
    /// `file`'s view has that module; `None` when it does not.
    pub(crate) fn view_use(&self, roots: &[PathBuf], project_root: &Path, file: &Path, segments: &[String]) -> Option<Vec<String>> {
        match self.canonical_use(roots, project_root, file, segments) {
            UseOutcome::Rewrite(to) => Some(to),
            UseOutcome::Keep
                if self.owner(file) == Owner::Project && find_in_dirs(roots, project_root, segments).is_some() =>
            {
                Some(segments.to_vec())
            }
            _ => None,
        }
    }

    /// How `from` spells the module `file` in a `use`, in its own view:
    /// `stdlib::io::sync` in a project that imports the stdlib under
    /// `stdlib`, `io::sync` in a package that imports it unprefixed. `None`
    /// when `from` cannot see `file` (the project's modules from a package,
    /// a package the project does not declare).
    pub fn spelling(&self, roots: &[PathBuf], project_root: &Path, from: &Path, file: &Path) -> Option<String> {
        let target = self.owner(file);
        let viewer = self.owner(from);
        let rel = match target {
            Owner::Project => namespace_of_in_roots(roots, project_root, file)?,
            Owner::Package(i) => namespace_of_in_roots(&self.packages[i].dirs, project_root, file)?,
        };
        if target == viewer {
            return Some(rel);
        }
        let Owner::Package(i) = target else {
            return None;
        };
        match self.deps(viewer).iter().find(|d| d.package == i) {
            Some(Dep { prefix: Some(prefix), .. }) => Some(format!("{prefix}::{rel}")),
            Some(_) => Some(rel),
            None => matches!(viewer, Owner::Package(_)).then_some(rel),
        }
    }

    /// Every package's module directories.
    pub fn dirs(&self) -> impl Iterator<Item = &Path> {
        self.packages.iter().flat_map(|p| p.dirs.iter().map(PathBuf::as_path))
    }

    /// `segments` of package `i`, under its module name; an error when
    /// another module already has that name.
    fn target(&self, roots: &[PathBuf], project_root: &Path, i: usize, segments: &[String]) -> UseOutcome {
        let mut canonical = self.canon_segments(i);
        canonical.extend(segments.iter().cloned());
        let mine = self.find_in(i, project_root, segments);
        if mine.is_some() && mine != self.resolve(roots, project_root, &canonical) {
            let name = &self.packages[i].name;
            let other = self
                .resolve(roots, project_root, &canonical)
                .map(|f| f.display().to_string())
                .unwrap_or_default();
            return UseOutcome::Error(
                format!(
                    "module `{}` of package `{name}` has the same name as `{other}`",
                    canonical.join("::")
                ),
                Some(format!(
                    "import package `{name}` under a prefix in the project (`{name} = {{ …, prefix = \"…\" }}` in coil.toml)"
                )),
            );
        }
        UseOutcome::Rewrite(canonical)
    }
}

/// [`resolve_use_in_roots`] with the item as the last of `segments`.
fn find_in_dirs(dirs: &[PathBuf], project_root: &Path, segments: &[String]) -> Option<PathBuf> {
    let (name, path) = segments.split_last()?;
    resolve_use_in_roots(dirs, project_root, path, name)
}

#[cfg(test)]
#[path = "packages.tests.rs"]
mod tests;

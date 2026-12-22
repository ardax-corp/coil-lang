//! Module lookup through the build's packages ([`crate::packages`]): every
//! `use`/`mod` lookup and module name of the pipeline goes through here, so
//! a build without `--package` keeps the one global namespace of `--root`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use parser::ast::{Expression, Output};
use reporting::{ErrorCode, Message};

use super::Pipeline;
use crate::module_roots::{namespace_of_in_roots, resolve_mod_in_roots, resolve_use_in_roots};
use crate::packages::{Packages, UseOutcome};

/// What [`Pipeline::resolve_use`] needs, owned.
pub(super) struct UseLookup {
    packages: Option<Arc<Packages>>,
    roots: Vec<PathBuf>,
    project_root: PathBuf,
}

impl UseLookup {
    /// `path` (`io::sync::println`, `json::Value`) written in `file`, with
    /// the module it starts with renamed to that module's name in the
    /// build; `None` when it keeps its spelling.
    pub(super) fn qualified_path(&self, file: &Path, path: &str) -> Option<String> {
        let packages = self.packages.as_deref()?;
        if !path.contains("::") {
            return None;
        }
        let segments: Vec<String> = path.split("::").map(str::to_string).collect();
        let virtual_modules = crate::typechecking::VirtualModules::new();
        // The longest leading module path that is a module of the view.
        for k in (1..segments.len()).rev() {
            let module = &segments[..k];
            let (last, head) = module.split_last()?;
            if virtual_modules.resolves_use(head, last) || crate::macros::embedded_use(head, last).is_some() {
                return None;
            }
            if let UseOutcome::Rewrite(to) = packages.canonical_use(&self.roots, &self.project_root, file, module) {
                if to == module {
                    return None;
                }
                let mut out = to;
                out.extend(segments[k..].iter().cloned());
                return Some(out.join("::"));
            }
        }
        None
    }

    pub(super) fn resolve_use(&self, path: &[String], name: &str) -> Option<PathBuf> {
        resolve_use_with(self.packages.as_deref(), &self.roots, &self.project_root, path, name)
    }
}

fn resolve_use_with(
    packages: Option<&Packages>,
    roots: &[PathBuf],
    project_root: &Path,
    path: &[String],
    name: &str,
) -> Option<PathBuf> {
    match packages {
        None => resolve_use_in_roots(roots, project_root, path, name),
        Some(p) => {
            let mut segments = path.to_vec();
            segments.push(name.to_string());
            p.resolve(roots, project_root, &segments)
        }
    }
}

impl Pipeline {
    /// Use these packages instead of the ones `--package` / `--dep` gave
    /// the process (`None`: one namespace).
    pub fn set_packages(&mut self, packages: Option<Packages>) {
        self.packages = packages.filter(|p| !p.is_empty()).map(Arc::new);
    }

    /// The file of the module `use path::name` names, after
    /// [`Self::canonicalize_uses`] rewrote it.
    pub(super) fn resolve_use(&self, path: &[String], name: &str) -> Option<PathBuf> {
        resolve_use_with(self.packages.as_deref(), &self.roots, &self.project_root, path, name)
    }

    /// What [`UseLookup::qualified_path`] needs, when the build has
    /// packages.
    pub(super) fn qualified_path_lookup(&self) -> Option<UseLookup> {
        self.packages.as_ref().map(|_| self.use_lookup())
    }

    /// [`Self::resolve_use`] that borrows nothing of the pipeline.
    pub(super) fn use_lookup(&self) -> UseLookup {
        UseLookup { packages: self.packages.clone(), roots: self.roots.clone(), project_root: self.project_root.clone() }
    }

    /// The first segment of `use path::name` after a package's prefix:
    /// `io` for `use stdlib::io::sync` when `stdlib` is a prefix.
    pub(super) fn top_module<'a>(&self, path: &'a [String], name: &'a str) -> &'a str {
        let first = path.first().map(String::as_str).unwrap_or(name);
        match &self.packages {
            Some(p) if p.is_prefix(first) => path.get(1).map(String::as_str).unwrap_or(name),
            _ => first,
        }
    }

    /// `mod name;` in `file`.
    pub(super) fn resolve_mod(&self, file: &Path, name: &str) -> Option<PathBuf> {
        match &self.packages {
            None => resolve_mod_in_roots(&self.roots, &self.project_root, name),
            Some(p) => p.resolve_mod(&self.roots, &self.project_root, file, name),
        }
    }

    /// The module path of `file` (not the entry file's `""`); `None` when
    /// no root holds it.
    pub fn module_namespace(&self, file: &Path) -> Option<String> {
        match &self.packages {
            None => namespace_of_in_roots(&self.roots, &self.project_root, file),
            Some(p) => p.namespace_of(&self.roots, &self.project_root, file),
        }
    }

    /// Rewrite each top-level `use` of `ast` (the file `file`) to the name
    /// the build gives the module it imports. Returns the mistakes found.
    pub(super) fn canonicalize_uses(&self, file: &Path, ast: &mut Output<'_>) -> Vec<Message> {
        let mut errors = Vec::new();
        if let Some(packages) = &self.packages
            && crate::macros::embedded_module(file).is_none()
        {
            self.canonicalize_node(packages, file, ast, &mut errors);
        }
        errors
    }

    fn canonicalize_node(&self, packages: &Packages, file: &Path, node: &mut Output<'_>, errors: &mut Vec<Message>) {
        let range = node.0.into_range();
        match node.1.as_mut() {
            Expression::Program(children) | Expression::Fragment(children) | Expression::Block(children) => {
                for child in children {
                    self.canonicalize_node(packages, file, child, errors);
                }
            }
            Expression::Use { path, name, .. } => {
                if crate::macros::embedded_use(path, name).is_some()
                    || crate::typechecking::VirtualModules::new().resolves_use(path, name)
                {
                    return;
                }
                let glob = name == "*";
                let mut segments = path.clone();
                if !glob {
                    segments.push(name.clone());
                }
                match packages.canonical_use(&self.roots, &self.project_root, file, &segments) {
                    UseOutcome::Keep => {}
                    UseOutcome::Rewrite(mut to) => {
                        if to != segments {
                            if !glob {
                                *name = to.pop().unwrap_or_default();
                            }
                            *path = to;
                        }
                    }
                    UseOutcome::Error(text, help) => {
                        let mut msg = Message::error(ErrorCode::IoError, text, range);
                        if let Some(help) = help {
                            msg.with_help(help);
                        }
                        errors.push(msg);
                    }
                }
            }
            _ => {}
        }
    }
}

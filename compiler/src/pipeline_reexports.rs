//! Re-exports (`pub use`, #2864): after discovery, every `use m::x` whose
//! module `m` only re-exports `x` (`pub use a::{x};` in `m`) is rewritten to
//! import the item from the module that declares it, so the checker and
//! every later stage see a plain import of `a::x`. The spelling as written
//! is kept in [`Expression::Use`]'s `written` and restored before each run,
//! so a cached AST follows a later edit of `m`.
//!
//! A module-qualified path to a re-exported item (`m::x(1)`, `new m::C()`,
//! `m::C` as a type, `m::E::V` as a constructor or a pattern, #2899) is
//! rewritten the same way, to `a::x`. Its new text is owned by the file's
//! cache entry ([`crate::ast_cache::RenamedPaths`]), which also maps it back
//! to the spelling as written, put back before each run.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::path::PathBuf;

use parser::ast::{Contract, Expression, MatchArm, Output, Pattern, PatternOutput, PatternPayload, TypeParam};

use super::Pipeline;
use crate::ast_cache::RenamedPaths;

/// An imported item: its module path and name.
type ItemPath = (Vec<String>, String);

/// What one module re-exports: local name -> the item it imports.
type Exports = HashMap<String, ItemPath>;

impl Pipeline {
    /// Rewrite every top-level `use` of a re-exported name in the discovered
    /// files (see the module docs).
    pub(super) fn resolve_reexports(&mut self) {
        let files: Vec<PathBuf> = self.worklist.iter().map(|w| w.file.clone()).collect();
        let mut exports: HashMap<PathBuf, Exports> = HashMap::default();
        let packages = self.qualified_path_lookup();
        for file in &files {
            let Some((ast, renamed)) = self.ast_cache.get_mut(file).and_then(|c| c.ast_and_renamed_paths_mut())
            else {
                continue;
            };
            restore_written(ast);
            restore_paths(ast, renamed);
            // A qualified path names a module the way the file's package
            // sees it: give it the module's name in the build.
            if let Some(lookup) = &packages
                && crate::macros::embedded_module(file).is_none()
            {
                let mut memo: HashMap<String, Option<String>> = HashMap::default();
                rewrite_paths(ast, renamed, &mut |path| {
                    memo.entry(path.to_string()).or_insert_with(|| lookup.qualified_path(file, path)).clone()
                });
            }
            let mut out = Exports::default();
            collect_exports(ast, &mut out);
            if !out.is_empty() {
                exports.insert(file.clone(), out);
            }
        }
        if exports.is_empty() {
            return;
        }
        let virtual_modules = crate::typechecking::VirtualModules::new();
        let lookup = self.use_lookup();
        let resolve = |path: &[String], name: &str| -> Option<ItemPath> {
            let mut at = (path.to_vec(), name.to_string());
            let mut moved = false;
            // A chain of re-exports is at most one hop per module; a longer
            // one is a cycle, which discovery reports.
            for _ in 0..=files.len() {
                if at.1 == "*" || virtual_modules.resolves_use(&at.0, &at.1) {
                    break;
                }
                // A module embedded in the compiler (`task`) or a file on the roots.
                let file = crate::macros::embedded_use(&at.0, &at.1)
                    .map(|(file, _)| file)
                    .or_else(|| lookup.resolve_use(&at.0, &at.1));
                let Some(file) = file else {
                    break;
                };
                let Some(next) = exports.get(&file).and_then(|e| e.get(&at.1)) else {
                    break;
                };
                at = next.clone();
                moved = true;
            }
            moved.then_some(at)
        };
        let mut rewrites: Vec<(PathBuf, Vec<Rewrite>)> = Vec::new();
        for file in &files {
            let Some(ast) = self.ast_cache.get(file).and_then(|c| c.ast()) else {
                continue;
            };
            let mut found = Vec::new();
            plan_rewrites(ast, &mut Vec::new(), &resolve, &mut found);
            if !found.is_empty() {
                rewrites.push((file.clone(), found));
            }
        }
        for (file, found) in rewrites {
            let Some(ast) = self.ast_cache.get_mut(&file).and_then(|c| c.ast_mut()) else {
                continue;
            };
            for r in found {
                apply_rewrite(ast, &r.at, r.to);
            }
        }
        // Qualified paths. Only a path whose first segment starts the name
        // of a module that re-exports something can change.
        let firsts: Option<HashSet<String>> = self
            .worklist
            .iter()
            .filter(|w| exports.contains_key(&w.file))
            .map(|w| w.namespace.as_deref().map(|ns| ns.split("::").next().unwrap_or(ns).to_string()))
            .collect();
        let mut memo: HashMap<String, Option<String>> = HashMap::default();
        let mut canonical = |path: &str| -> Option<String> {
            let first = path.split("::").next()?;
            if firsts.as_ref().is_some_and(|f| !f.contains(first)) {
                return None;
            }
            memo.entry(path.to_string())
                .or_insert_with(|| canonical_path(path, &resolve))
                .clone()
        };
        for file in &files {
            let Some((ast, renamed)) = self.ast_cache.get_mut(file).and_then(|c| c.ast_and_renamed_paths_mut())
            else {
                continue;
            };
            rewrite_paths(ast, renamed, &mut canonical);
        }
    }
}

/// `path` (`m::x`, `m::E::V`, `a::b::x`) with its first `module::item` that
/// names a re-exported item replaced by the item's own path; `None` when
/// no part of it names one.
fn canonical_path(path: &str, resolve: &dyn Fn(&[String], &str) -> Option<ItemPath>) -> Option<String> {
    let segments: Vec<&str> = path.split("::").collect();
    let is_ident = |s: &&str| {
        s.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
            && s.chars().all(|c| c.is_alphanumeric() || c == '_')
    };
    if segments.len() < 2 || !segments.iter().all(is_ident) {
        return None;
    }
    for k in 1..segments.len() {
        let module: Vec<String> = segments[..k].iter().map(|s| s.to_string()).collect();
        let Some((to_path, to_name)) = resolve(&module, segments[k]) else {
            continue;
        };
        let mut out: Vec<&str> = to_path.iter().map(String::as_str).collect();
        out.push(&to_name);
        out.extend(&segments[k + 1..]);
        return Some(out.join("::"));
    }
    None
}

/// Replace every path in `ast` that `canonical` gives another spelling,
/// keeping the spelling as written in `renamed`.
fn rewrite_paths(
    ast: &mut Output<'static>,
    renamed: &mut RenamedPaths,
    canonical: &mut dyn FnMut(&str) -> Option<String>,
) {
    for_each_path(ast, &mut |field| match field {
        PathField::Whole(s) => {
            if let Some(to) = canonical(s) {
                *s = renamed.rename(s, &to);
            }
        }
        PathField::Split(owner, member) => {
            let Some(to) = canonical(&format!("{owner}::{member}")) else {
                return;
            };
            let Some((to_owner, to_member)) = to.rsplit_once("::") else {
                return;
            };
            if to_owner != *owner {
                *owner = renamed.rename(owner, to_owner);
            }
            if to_member != *member {
                *member = renamed.rename(member, to_member);
            }
        }
    });
}

/// [`rewrite_paths`] for macro output before it is spliced: `canonical`
/// gets each path and the address of the text it was parsed from (the
/// owner's, for an `owner::member` pair), and the new text is
/// [`RenamedPaths::own`]ed, so no later run puts the old spelling back.
pub(super) fn own_paths(
    ast: &mut Output<'static>,
    renamed: &mut RenamedPaths,
    canonical: &mut dyn FnMut(usize, &str) -> Option<String>,
) {
    for_each_path(ast, &mut |field| match field {
        PathField::Whole(s) => {
            if let Some(to) = canonical(s.as_ptr() as usize, s) {
                *s = renamed.own(&to);
            }
        }
        PathField::Split(owner, member) => {
            let Some(to) = canonical(owner.as_ptr() as usize, &format!("{owner}::{member}")) else {
                return;
            };
            let Some((to_owner, to_member)) = to.rsplit_once("::") else {
                return;
            };
            if to_owner != *owner {
                *owner = renamed.own(to_owner);
            }
            if to_member != *member {
                *member = renamed.own(to_member);
            }
        }
    });
}

/// Put back the spelling of every path an earlier [`rewrite_paths`] changed.
fn restore_paths(ast: &mut Output<'static>, renamed: &RenamedPaths) {
    if renamed.is_empty() {
        return;
    }
    let restore = |s: &mut &'static str| {
        if let Some(w) = renamed.written(s) {
            *s = w;
        }
    };
    for_each_path(ast, &mut |field| match field {
        PathField::Whole(s) => restore(s),
        PathField::Split(owner, member) => {
            restore(owner);
            restore(member);
        }
    });
}

/// A string of the AST that may hold a module-qualified path: one
/// `a::b::x`, or the two halves of an `owner::member` the parser split.
enum PathField<'a> {
    Whole(&'a mut &'static str),
    Split(&'a mut &'static str, &'a mut &'static str),
}

/// Call `f` on every path string in `node` and below: names, types, `new`
/// heads, qualified accesses and constructors, patterns, trait names of
/// bounds, `where` clauses and impls, and contract clauses.
fn for_each_path(node: &mut Output<'static>, f: &mut dyn FnMut(PathField<'_>)) {
    use Expression as E;
    match node.1.as_mut() {
        E::Identifier(s) | E::Type(s) | E::TypeApp { name: s, .. } => f(PathField::Whole(s)),
        // `m::C` and `m::C<T>` as a type parse as a projection.
        E::QualifiedAccess { owner, member } | E::TypeProjection { owner, name: member, .. } => {
            f(PathField::Split(owner, member))
        }
        E::Construct { enum_name, variant_name, .. } => f(PathField::Split(enum_name, variant_name)),
        E::Function { type_params, where_constraints, contracts, .. } => {
            type_param_paths(type_params, f);
            for c in where_constraints {
                f(PathField::Whole(&mut c.class));
                c.args.iter_mut().for_each(|a| for_each_path(a, f));
            }
            contract_paths(contracts, f);
        }
        E::Class { type_params, invariants, .. } => {
            type_param_paths(type_params, f);
            contract_paths(invariants, f);
        }
        E::Implementation { owner, type_params, .. } => {
            f(PathField::Whole(owner));
            type_param_paths(type_params, f);
        }
        E::TypeClassImpl { class, type_params, .. } => {
            f(PathField::Whole(class));
            type_param_paths(type_params, f);
        }
        E::TypeClass { type_params, .. } | E::TypeAlias { type_params, .. } => type_param_paths(type_params, f),
        E::Loop { contracts, .. } => contract_paths(contracts, f),
        E::Match { arms, .. } => arms.iter_mut().for_each(|arm| arm_paths(arm, f)),
        E::IfLet { then_arm, else_arm: other, .. } | E::WhileLet { then_arm, on_miss: other, .. } => {
            arm_paths(then_arm, f);
            arm_paths(other, f);
        }
        _ => {}
    }
    node.1.for_each_child_mut(&mut |child| for_each_path(child, f));
}

fn type_param_paths(params: &mut [TypeParam<'static>], f: &mut dyn FnMut(PathField<'_>)) {
    for p in params {
        p.bounds.iter_mut().for_each(|b| f(PathField::Whole(b)));
    }
}

fn contract_paths(contracts: &mut [Contract<'static>], f: &mut dyn FnMut(PathField<'_>)) {
    contracts.iter_mut().for_each(|c| for_each_path(&mut c.expr, f));
}

fn arm_paths(arm: &mut MatchArm<'static>, f: &mut dyn FnMut(PathField<'_>)) {
    pattern_paths(&mut arm.pattern, f);
}

fn pattern_paths(pattern: &mut PatternOutput<'static>, f: &mut dyn FnMut(PathField<'_>)) {
    if let Pattern::Constructor { enum_name, variant_name, payload } = &mut pattern.1 {
        f(PathField::Split(enum_name, variant_name));
        match payload {
            PatternPayload::Unit => {}
            PatternPayload::Tuple(parts) => parts.iter_mut().for_each(|p| pattern_paths(p, f)),
            PatternPayload::Record(fields) => fields.iter_mut().for_each(|p| pattern_paths(&mut p.pattern, f)),
        }
    }
}

/// A `use` to rewrite: its position (child indices from the file's root)
/// and the item it imports.
struct Rewrite {
    at: Vec<usize>,
    to: ItemPath,
}

fn children_mut<'a, 'e>(node: &'a mut Output<'e>) -> Option<&'a mut Vec<Output<'e>>> {
    match node.1.as_mut() {
        Expression::Program(children) | Expression::Fragment(children) | Expression::Block(children) => {
            Some(children)
        }
        _ => None,
    }
}

fn children<'a, 'e>(node: &'a Output<'e>) -> Option<&'a Vec<Output<'e>>> {
    match node.1.as_ref() {
        Expression::Program(children) | Expression::Fragment(children) | Expression::Block(children) => {
            Some(children)
        }
        _ => None,
    }
}

/// Put back the spelling of every `use` an earlier run rewrote.
fn restore_written(node: &mut Output<'_>) {
    if let Some(children) = children_mut(node) {
        for child in children {
            restore_written(child);
        }
        return;
    }
    if let Expression::Use { path, name, alias, written, .. } = node.1.as_mut()
        && let Some(w) = written.take()
    {
        (*path, *name, *alias) = *w;
    }
}

/// The names `node`'s top-level `pub use`s re-export.
fn collect_exports(node: &Output<'_>, out: &mut Exports) {
    if let Some(children) = children(node) {
        for child in children {
            collect_exports(child, out);
        }
        return;
    }
    if let Expression::Use { path, name, alias, public: true, .. } = node.1.as_ref()
        && name != "*"
    {
        let local = alias.clone().unwrap_or_else(|| name.clone());
        out.entry(local).or_insert_with(|| (path.clone(), name.clone()));
    }
}

fn plan_rewrites(
    node: &Output<'_>,
    at: &mut Vec<usize>,
    resolve: &dyn Fn(&[String], &str) -> Option<ItemPath>,
    out: &mut Vec<Rewrite>,
) {
    if let Some(children) = children(node) {
        for (i, child) in children.iter().enumerate() {
            at.push(i);
            plan_rewrites(child, at, resolve, out);
            at.pop();
        }
        return;
    }
    if let Expression::Use { path, name, .. } = node.1.as_ref()
        && let Some(to) = resolve(path, name)
    {
        out.push(Rewrite { at: at.clone(), to });
    }
}

fn apply_rewrite(root: &mut Output<'_>, at: &[usize], to: ItemPath) {
    let mut node = root;
    for &i in at {
        let Some(child) = children_mut(node).and_then(|c| c.get_mut(i)) else {
            return;
        };
        node = child;
    }
    if let Expression::Use { path, name, alias, written, .. } = node.1.as_mut() {
        let local = alias.clone().unwrap_or_else(|| name.clone());
        let orig = (std::mem::take(path), std::mem::take(name), alias.clone());
        (*path, *name) = to;
        if *name != local {
            *alias = Some(local);
        }
        *written = Some(Box::new(orig));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parser::Pratt;

    /// `facade` re-exports `bump`, `Item` and `Kind` of `defs`, and `bump`
    /// again as `next`.
    fn resolve(path: &[String], name: &str) -> Option<ItemPath> {
        if path != ["facade"] {
            return None;
        }
        let to = match name {
            "bump" | "next" => "bump",
            "Item" | "Kind" => name,
            _ => return None,
        };
        Some((vec!["defs".to_string()], to.to_string()))
    }

    fn parse(src: &str) -> Output<'static> {
        let src: &'static str = Box::leak(src.to_string().into_boxed_str());
        Pratt::default().parse(src).expect("parses")
    }

    #[test]
    fn reexport_canonical_path_follows_the_first_module_item() {
        assert_eq!(canonical_path("facade::bump", &resolve).as_deref(), Some("defs::bump"));
        assert_eq!(canonical_path("facade::next", &resolve).as_deref(), Some("defs::bump"));
        assert_eq!(canonical_path("facade::Kind::One", &resolve).as_deref(), Some("defs::Kind::One"));
        assert_eq!(canonical_path("facade::hidden", &resolve), None);
        assert_eq!(canonical_path("Kind::One", &resolve), None);
        assert_eq!(canonical_path("bump", &resolve), None);
    }

    #[test]
    fn reexport_qualified_paths_rewrite_and_restore() {
        let src = "fn f(facade::Item i) -> facade::Kind {
            let k = facade::Kind::One(facade::next(new facade::Item(1).n));
            return match k {
                facade::Kind::One(n) => facade::Kind::One(facade::bump(n)),
                facade::Kind::Two => k,
            };
        }";
        let mut ast = parse(src);
        let written = ast.1.to_string();
        let mut renamed = RenamedPaths::default();
        let mut canonical = |p: &str| canonical_path(p, &resolve);
        rewrite_paths(&mut ast, &mut renamed, &mut canonical);
        let rewritten = ast.1.to_string();
        assert!(!rewritten.contains("facade::"), "{rewritten}");
        assert!(!rewritten.contains("next"), "{rewritten}");
        assert!(rewritten.contains("defs::Item") && rewritten.contains("defs::Kind::One"), "{rewritten}");
        // A second run starts from the spelling as written and gives the
        // same tree again.
        restore_paths(&mut ast, &renamed);
        assert_eq!(ast.1.to_string(), written);
        rewrite_paths(&mut ast, &mut renamed, &mut canonical);
        assert_eq!(ast.1.to_string(), rewritten);
        restore_paths(&mut ast, &renamed);
        assert_eq!(ast.1.to_string(), written);
    }
}

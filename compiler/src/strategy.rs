//! Resolve a program's ownership policy before lowering its bodies. Only
//! capability combinations the runtime can implement are accepted.
use common::MemoryStrategy;
use parser::ast::{Expression as E, Output, Visibility};

const CAPABILITIES: [&str; 5] = ["counts", "counts_all", "frees", "collects", "traces"];

fn capability(method: &Output<'_>) -> Result<(&'static str, bool), String> {
    let E::Method(Visibility::Public, f) = method.1.as_ref() else {
        return Err("a memory strategy needs public static methods".into());
    };
    let E::Function { name, is_static: true, is_coro: false, attrs, type_params, args, returns: Some(ret), body: Some(body), .. } = f.1.as_ref() else {
        return Err("a memory strategy capability must be a static function returning bool".into());
    };
    let Some(&cap) = CAPABILITIES.iter().find(|c| *c == name) else {
        return Err(format!("unknown memory strategy capability `{name}`"));
    };
    if !attrs.iter().any(|a| a.name == "no_alloc") || !type_params.is_empty()
        || !matches!(args.1.as_ref(), E::Fragment(v) if v.is_empty())
        || !matches!(ret.1.as_ref(), E::Type("bool"))
    {
        return Err(format!("expected `#[no_alloc] pub static fn {cap}() -> bool`"));
    }
    let value = match body.1.as_ref() {
        E::Block(items) if items.len() == 1 => {
            let stmt = match items[0].1.as_ref() { E::Statement(inner) => inner.1.as_ref(), e => e };
            match stmt {
                E::Return(e) | E::ImplicitReturn(e) => crate::typechecking::const_eval::eval_bool_const(e, &|_| None),
                _ => None,
            }
        },
        _ => None,
    };
    value.map(|v| (cap, v)).ok_or_else(|| format!("memory strategy capability `{cap}` must return a compile-time constant"))
}

fn policy(methods: &[Output<'_>]) -> Result<MemoryStrategy, String> {
    let mut caps = std::collections::HashMap::new();
    for method in methods {
        let (cap, value) = capability(method)?;
        if caps.insert(cap, value).is_some() {
            return Err(format!("duplicate memory strategy capability `{cap}`"));
        }
    }
    for cap in CAPABILITIES {
        if !caps.contains_key(cap) {
            return Err(format!("missing memory strategy capability `{cap}`"));
        }
    }
    let bits = CAPABILITIES.map(|cap| caps[cap]);
    MemoryStrategy::ALL.into_iter()
        .find(|m| [m.counts(), m.counts_all(), m.frees(), m.collects(), m.traces()] == bits)
        .ok_or_else(|| "the runtime cannot implement this combination of memory strategy capabilities".into())
}

/// Only an impl of the imported language trait selects a policy. A local
/// trait of the same name must never affect memory management.
fn selected(ast: &Output<'_>, name: &str) -> Option<Result<MemoryStrategy, String>> {
    let E::Program(items) = ast.1.as_ref() else { return None };
    let binding = items.iter().find_map(|item| match item.1.as_ref() {
        E::Use { path, name, alias, .. } if path == &["mem"] && (name == "Strategy" || name == "*") =>
            Some(alias.as_deref().unwrap_or("Strategy")),
        _ => None,
    })?;
    items.iter().find_map(|item| match item.1.as_ref() {
        E::TypeClassImpl { class, args, type_params, methods, .. }
            if *class == binding && matches!(args.as_slice(), [(_, t)] if matches!(t.as_ref(), E::Type(n) if *n == name)) =>
        {
            Some(if type_params.is_empty() { policy(methods) } else { Err("a memory strategy must be a concrete type".into()) })
        }
        _ => None,
    })
}

use parser::ast::{AttrArgs, AttrLit, FieldModifier};
use std::collections::{HashMap, HashSet};

/// Class fields belong to the allocator. Only unbound names configure
/// the underlying heap. Apply each layer once so main can override defaults.
#[derive(Default)]
pub(crate) struct Config<'a> {
    pub options: common::MemoryOptions,
    fields: HashMap<String, AttrLit<'a>>,
}

impl<'a> Config<'a> {
    pub fn apply(&mut self, args: &AttrArgs<'a>, policy: MemoryStrategy, fields: &[Output<'_>]) -> Result<(), String> {
        let AttrArgs::Named(_, pairs) = args else { return Ok(()) };
        let mut seen = HashSet::new();
        for &(key, ref value) in pairs {
            let field = fields.iter().find_map(|(_, f)| match f.as_ref() {
                E::Field { name, modifier, ty, .. } if name.1.to_string() == key => Some((modifier, ty)),
                _ => None,
            });
            let alias = field.is_none() && key == "arena_size" && policy == MemoryStrategy::Arena;
            let name = if alias { "capacity" } else { key };
            if !seen.insert(name) {
                return Err(format!("duplicate allocator argument `{key}`"));
            }
            if let Some((modifier, ty)) = field {
                if *modifier != FieldModifier::Static {
                    return Err(format!("allocator argument `{key}` needs a static field"));
                }
                let actual = match value {
                    AttrLit::Int(_) => "int", AttrLit::Bool(_) => "bool", AttrLit::Float(_) => "float", AttrLit::String(_) => "string",
                };
                if !matches!(ty.1.as_ref(), E::Type(t) if *t == actual) {
                    return Err(format!("allocator field `{key}` expects `{}`, got `{actual}`", ty.1));
                }
                self.fields.insert(key.to_owned(), value.clone());
                continue;
            }
            let slot = match name {
                "capacity" => &mut self.options.capacity,
                "gc_threshold" if policy.collects() => &mut self.options.gc_threshold,
                "growth_factor" if policy.collects() => &mut self.options.growth_factor,
                "max_depth" if policy == MemoryStrategy::Counting => &mut self.options.max_depth,
                _ => return Err(format!("unknown allocator argument `{key}` for {}", policy.type_name())),
            };
            let min = if name == "growth_factor" { 2 } else { 1 };
            match value {
                AttrLit::Int(n) if *n >= min => *slot = *n as u64,
                _ => return Err(format!("allocator argument `{key}` must be an integer >= {min}")),
            }
        }
        Ok(())
    }

    /// Replace the initializer before typechecking. A string supplied by
    /// another module needs storage in the defining module's cache entry.
    pub fn initialize(self, cache: &mut crate::ast_cache::CachedAst, class: &str) {
        let values: HashMap<_, _> = self.fields.into_iter().map(|(key, value)| {
            let e = match value {
                AttrLit::Int(n) => E::Integer(n),
                AttrLit::Bool(b) => E::Bool(b),
                AttrLit::Float(f) => E::Float(f),
                AttrLit::String(s) => E::String(cache.keep_literal(s)),
            };
            (key, e)
        }).collect();
        let Some(E::Program(items)) = cache.ast_mut().map(|a| a.1.as_mut()) else { return };
        for (_, node) in items {
            if let E::Class { name, fields, .. } = node.as_mut() && *name == class {
                for (_, field) in fields {
                    if let E::Field { name, init: Some((_, expr)), .. } = field.as_mut()
                        && let Some(value) = values.get(&name.1.to_string()) {
                        **expr = value.clone();
                    }
                }
            }
        }
    }
}

pub(crate) struct Registration<'a> {
    pub key: &'a str,
    pub ty: &'a str,
    pub policy: MemoryStrategy,
    pub config: Config<'a>,
}

/// Collect class registrations before tree shaking removes unused types.
pub(crate) fn registrations<'a>(ast: &Output<'a>) -> Vec<(parser::SimpleSpan, Result<Registration<'a>, String>)> {
    let E::Program(items) = ast.1.as_ref() else { return vec![] };
    let mut out = Vec::new();
    for (span, node) in items {
        let E::Class { name, type_params, attrs, fields, .. } = node.as_ref() else { continue };
        let mut marks = attrs.iter().filter(|a| a.name == "allocator");
        let Some(mark) = marks.next() else { continue };
        let result = (|| {
            let key = match &mark.args {
                AttrArgs::Idents(names) if names.len() == 1 => Some(names[0]),
                AttrArgs::Named(key, _) => Some(*key),
                _ => None,
            };
            let Some(key) = key.filter(|_| marks.next().is_none() && type_params.is_empty()) else {
                return Err("expected one `#[allocator(Name)]` on a concrete class".into());
            };
            let policy = selected(ast, name).unwrap_or_else(|| Err(format!("allocator `{name}` needs an impl of `mem::Strategy` in its module")))?;
            let mut config = Config::default();
            config.apply(&mark.args, policy, fields)?;
            Ok(Registration { key, ty: name, policy, config })
        })();
        out.push((*span, result));
    }
    out
}

pub fn fields<'a>(ast: &'a Output<'static>, class: &str) -> &'a [Output<'static>] {
    let E::Program(items) = ast.1.as_ref() else { return &[] };
    items.iter().find_map(|(_, node)| match node.as_ref() {
        E::Class { name, fields, .. } if *name == class => Some(fields.as_slice()),
        _ => None,
    }).unwrap_or_default()
}

/// Resolve a directly imported strategy in its defining module, including
/// an alias at the use site. Only the defining module needs raw access.
pub(crate) fn imported<'a>(ast: &'a Output<'_>, name: &str) -> Option<(&'a [String], &'a str)> {
    let E::Program(items) = ast.1.as_ref() else { return None };
    items.iter().find_map(|item| match item.1.as_ref() {
        E::Use { path, name: original, alias, .. }
            if alias.as_deref().unwrap_or(original) == name && path != &["mem"] => Some((path.as_slice(), original.as_str())),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_policies_match_the_runtime() {
        let ast = parser::Pratt::default().parse(include_str!("prelude/mem.coil")).unwrap();
        let E::Program(items) = ast.1.as_ref() else { unreachable!() };
        let mut policies = Vec::new();
        for item in items {
            if let E::TypeClassImpl { class: "Strategy", args, methods, .. } = item.1.as_ref() {
                let profile = policy(methods).unwrap();
                assert_eq!(args[0].1.to_string(), profile.type_name());
                policies.push(profile);
            }
        }
        assert_eq!(policies, MemoryStrategy::ALL);
    }
}

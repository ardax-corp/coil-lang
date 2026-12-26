//! Resolve a program's ownership policy before lowering its bodies. Only
//! capability combinations the runtime can implement are accepted.
use common::{MemoryCapabilities, MemoryStrategy};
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

type Profile = (MemoryStrategy, MemoryCapabilities);

fn policy(methods: &[Output<'_>]) -> Result<Profile, String> {
    let mut caps = rustc_hash::FxHashMap::default();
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
    let identity = MemoryStrategy::ALL.into_iter()
        .find(|m| [m.counts(), m.counts_all(), m.frees(), m.collects(), m.traces()] == bits)
        .ok_or_else(|| "the runtime cannot implement this combination of memory strategy capabilities".to_owned())?;
    Ok((identity, MemoryCapabilities::from_values(bits)))
}

/// User modules must import the language trait. The sealed module
/// defines the trait itself and cannot import it from another module.
fn selected(ast: &Output<'_>, name: &str, embedded: bool) -> Option<Result<Profile, String>> {
    let E::Program(items) = ast.1.as_ref() else { return None };
    let binding = if embedded {
        "Strategy"
    } else {
        items.iter().find_map(|item| match item.1.as_ref() {
            E::Use { path, name, alias, .. } if path == &["mem"] && (name == "Strategy" || name == "*") =>
                Some(alias.as_deref().unwrap_or("Strategy")),
            _ => None,
        })?
    };
    let mut implementations = items.iter().filter_map(|item| match item.1.as_ref() {
        E::TypeClassImpl { class, args, type_params, methods, .. }
            if *class == binding && matches!(args.as_slice(), [(_, t)] if matches!(t.as_ref(), E::Type(n) if *n == name)) =>
        {
            Some(if type_params.is_empty() { policy(methods) } else { Err("a memory strategy must be a concrete type".into()) })
        }
        _ => None,
    });
    let first = implementations.next()?;
    if embedded && implementations.next().is_some() {
        return Some(Err(format!("duplicate embedded Strategy implementation for {name}")));
    }
    Some(first)
}

use parser::ast::{AttrArgs, AttrLit, FieldModifier};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

/// Class fields belong to the allocator. Only unbound names configure
/// the underlying heap. The attribute grammar admits only literal values.
#[derive(Default)]
pub(crate) struct Config<'a> {
    pub options: common::MemoryOptions,
    fields: HashMap<String, AttrLit<'a>>,
}

impl<'a> Config<'a> {
    pub fn apply(&mut self, args: &AttrArgs<'a>, policy: MemoryStrategy, fields: &[Output<'_>]) -> Result<(), String> {
        let AttrArgs::Named(_, pairs) = args else { return Ok(()) };
        let mut seen = HashSet::default();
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
                "gc_threshold" if bootstrap_memory_capabilities(policy).collects => &mut self.options.gc_threshold,
                "growth_factor" if bootstrap_memory_capabilities(policy).collects => &mut self.options.growth_factor,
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
    capabilities: MemoryCapabilities,
}

/// Collect class registrations before tree shaking removes unused types.
pub(crate) fn registrations<'a>(ast: &Output<'a>) -> Vec<(parser::SimpleSpan, Result<Registration<'a>, String>)> {
    registered(ast, false)
}

fn registered<'a>(ast: &Output<'a>, embedded: bool) -> Vec<(parser::SimpleSpan, Result<Registration<'a>, String>)> {
    let E::Program(items) = ast.1.as_ref() else { return vec![] };
    let mut out = Vec::new();
    for (span, node) in items {
        let E::Class { name, type_params, attrs, .. } = node.as_ref() else { continue };
        let mut marks = attrs.iter().filter(|a| a.name == "memory_strategy");
        let Some(mark) = marks.next() else { continue };
        let result = (|| {
            let key = match &mark.args {
                AttrArgs::Idents(names) if names.len() == 1 => Some(names[0]),
                _ => None,
            };
            let Some(key) = key.filter(|_| marks.next().is_none() && type_params.is_empty()) else {
                return Err("expected one `#[memory_strategy(Name)]` on a concrete class".into());
            };
            let (policy, capabilities) = selected(ast, name, embedded).unwrap_or_else(|| Err(format!("allocator `{name}` needs an impl of `mem::Strategy` in its module")))?;
            Ok(Registration { key, ty: name, policy, capabilities })
        })();
        out.push((*span, result));
    }
    out
}

/// The sealed prelude defines Strategy itself. Only this path may use its
/// unqualified impls without an import. Keep parser data off the hot path.
fn builtin_profiles(source: &str) -> Result<Vec<Profile>, String> {
    let ast = parser::Pratt::default().parse(source)
        .map_err(|_| "invalid embedded memory strategy module".to_string())?;
    let mut profiles: Vec<Profile> = Vec::new();
    for (_, registration) in registered(&ast, true) {
        let Registration { key, ty, policy, capabilities } = registration?;
        // The evaluated capabilities choose the profile. A changed ABI
        // meaning is an error, never a silent change to existing archives.
        if policy.name() != key || policy.type_name() != ty || profiles.iter().any(|p| p.0 == policy) {
            return Err(format!("inconsistent embedded memory policy for {ty}"));
        }
        profiles.push((policy, capabilities));
    }
    if profiles.len() != MemoryStrategy::ALL.len() {
        return Err("incomplete embedded memory strategy module".into());
    }
    profiles.sort_by_key(|p| p.0.code());
    Ok(profiles)
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static BUILTIN_CHOICE: std::cell::Cell<Option<MemoryStrategy>> = const { std::cell::Cell::new(None) };
}

static PROFILES: std::sync::LazyLock<Result<Vec<Profile>, String>> =
    std::sync::LazyLock::new(|| builtin_profiles(include_str!("prelude/mem.coil")));

/// Shared by lowering and the machine build script, including builds
/// that only execute archives and have no compiler at runtime.
pub fn bootstrap_memory_capabilities(memory: MemoryStrategy) -> MemoryCapabilities {
    let profiles = PROFILES.as_ref().expect("invalid sealed memory capabilities");
    let (identity, values) = profiles[usize::from(memory.code())];
    assert_eq!(identity, memory, "non-contiguous memory codes");
    values
}

pub(crate) fn builtin(key: &str) -> Result<MemoryStrategy, String> {
    let profiles = PROFILES.as_ref().map_err(Clone::clone)?;
    let selected = profiles.iter().map(|p| p.0).find(|m| m.name() == key).ok_or_else(|| {
        let names: Vec<_> = MemoryStrategy::ALL.iter().map(|m| m.name()).collect();
        format!("invalid --memory `{key}` (expected {})", names.join("|"))
    })?;
    #[cfg(test)]
    BUILTIN_CHOICE.set(Some(selected));
    Ok(selected)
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

// These are the reserved entry signatures of the runtime. Inherent
// methods are optional. The capability trait remains policy-only.
fn entry(policy: MemoryStrategy, method: &str) -> Option<(&'static str, usize)> {
    match method {
        "cycle_walk" => Some(("mem::slab::cycle_walk", 2)),
        "cycle_keep" => Some(("mem::slab::cycle_keep", 2)),
        "alloc" => Some((crate::macros::memory_hooks(policy)[2], 4)),
        "stack" => Some(("mem_rc::stack", 1)),
        "free_stack" => Some(("mem_rc::free_stack", 2)),
        "alloc_old" | "free" | "take_young" | "refill" | "free_young" | "scan" | "next_slot" | "alloc_bytes"
        | "realloc_bytes" | "free_bytes" => common::SLAB_HOOKS
            .into_iter()
            .find(|name| name.rsplit("::").next() == Some(method))
            .map(|name| (name, 2)),
        _ => None,
    }
}

pub(crate) type Overrides = Vec<(&'static str, String)>;

pub(crate) fn overrides(
    cache: &mut crate::ast_cache::CachedAst,
    class: &str,
    qualified: &str,
    policy: MemoryStrategy,
) -> Result<Overrides, String> {
    let Some(ast) = cache.ast_mut() else { return Ok(Vec::new()) };
    let constants: HashMap<_, _> = fields(ast, class)
        .iter()
        .filter_map(|(_, node)| {
            let E::Field {
                name,
                modifier: FieldModifier::Static,
                init: Some((_, init)),
                ..
            } = node.as_ref()
            else {
                return None;
            };
            // Parsed defaults have expression wrappers. Named allocator
            // arguments replace them with bare literals before this pass.
            let mut value = init.as_ref();
            while let E::Expr(inner) = value {
                value = inner.1.as_ref();
            }
            matches!(value, E::Integer(_) | E::Bool(_)).then(|| (name.1.to_string(), Box::new(value.clone())))
        })
        .collect();
    fn fold(expr: &mut Output<'static>, class: &str, constants: &HashMap<String, Box<E<'static>>>) {
        if let E::QualifiedAccess { owner, member }
        | E::Construct {
            enum_name: owner,
            variant_name: member,
            fields: parser::ast::EnumConstructPayload::Unit,
        } = expr.1.as_ref()
            && *owner == class
            && let Some(value) = constants.get(*member)
        {
            expr.1.clone_from(value);
            return;
        }
        expr.1.for_each_child_mut(&mut |child| fold(child, class, constants));
    }
    let mut hooks: Overrides = Vec::new();
    let E::Program(items) = ast.1.as_mut() else { return Ok(hooks) };
    for (_, node) in items {
        let E::Implementation { owner, methods, .. } = node.as_mut() else {
            continue;
        };
        if *owner != class {
            continue;
        }
        for (_, m) in methods {
            let E::Method(vis, f) = m.as_mut() else { continue };
            let E::Function {
                name,
                attrs,
                is_static,
                is_coro,
                args,
                returns,
                type_params,
                body,
                ..
            } = f.1.as_mut()
            else {
                continue;
            };
            let Some((hook, n)) = entry(policy, name) else { continue };
            let collector = matches!(*name, "cycle_keep" | "cycle_walk");
            if collector && policy != MemoryStrategy::Counting {
                return Err(format!("{name} requires Counting ownership and collection"));
            }
            let valid_args = matches!(args.1.as_ref(), E::Fragment(v) if v.len()==n && v.iter().all(|(_,arg)| {
                matches!(arg.as_ref(), E::Argument {ty:Some((_,ty)),is_rest:false,..} if matches!(ty.as_ref(),E::Type("int")))
            }));
            let unit = *name == "free_stack";
            let valid_ret = if *name == "cycle_keep" {
                matches!(returns,Some((_,ty)) if matches!(ty.as_ref(),E::Type("bool")))
            } else if unit {
                returns.is_none()
            } else {
                matches!(returns,Some((_,ty)) if matches!(ty.as_ref(),E::Type("int")))
            };
            if !matches!(vis, Visibility::Public)
                || !*is_static
                || *is_coro
                || !type_params.is_empty()
                || !attrs.iter().any(|a| a.name == "no_alloc")
                || !valid_args
                || !valid_ret
                || body.is_none()
            {
                let ret = if unit { "unit" } else if *name == "cycle_keep" { "bool" } else { "int" };
                return Err(format!(
                    "expected #[no_alloc] pub static fn {name} with {n} int arguments returning {ret}"
                ));
            }
            if hooks.iter().any(|(target, _)| *target == hook) {
                return Err(format!("duplicate allocator method `{name}`"));
            }
            fold(body.as_mut().unwrap(), class, &constants);
            hooks.push((hook, format!("{qualified}::{name}")));
        }
    }
    for group in [&["alloc_bytes", "realloc_bytes", "free_bytes"][..], &["stack", "free_stack"]] {
        let n = hooks
            .iter()
            .filter(|(h, _)| group.contains(&h.rsplit("::").next().unwrap()))
            .count();
        if n != 0 && n != group.len() {
            return Err(format!("implement {} together", group.join(", ")));
        }
    }
    Ok(hooks)
}

// Check the intersection of the native hook lowering and the embedded
// interpreter before allowing a user body into a trusted strategy slot.
pub(crate) fn check_hook(f: &crate::mir::MirFunc, target: &str) -> Result<(), String> {
    use crate::mir::{MirBinOp, MirConst, MirInst as I, MirUnaryOp, Terminator};
    let collector = matches!(target, "mem::slab::cycle_keep" | "mem::slab::cycle_walk");
    if collector {
        // A stopped heap cannot yield. Reject cycles even in branches
        // reached only on later steps of a traversal.
        fn visit(f: &crate::mir::MirFunc, i: usize, state: &mut [u8]) -> bool {
            if state[i] != 0 {
                return state[i] == 2;
            }
            state[i] = 1;
            if let Some(term) = &f.blocks[i].term {
                for next in term.succs() {
                    if !visit(f, next.index(), state) {
                        return false;
                    }
                }
            }
            state[i] = 2;
            true
        }
        let n = f.blocks.len();
        if n > 512 || !visit(f, f.entry.index(), &mut vec![0; n]) {
            return Err(format!("{target} must be acyclic with at most 512 blocks"));
        }
    }
    let stack = crate::macros::STACK_HOOKS.contains(&target);
    let bytes = target.ends_with("_bytes");
    let alloc = target.ends_with("::alloc") || target.ends_with("::refill");
    let mut constants = HashSet::default();
    if f.types.len() > 512 {
        return Err(format!("allocator hook {} exceeds 512 registers", f.name));
    }
    for b in &f.blocks {
        for inst in &b.insts {
            let ok = match inst {
                I::Probe { .. } | I::Phi { .. } | I::Cmp { .. } => true,
                I::Const {
                    dest,
                    c: MirConst::I64(_) | MirConst::Bool(_),
                } => {
                    constants.insert(*dest);
                    true
                }
                I::Unary {
                    op: MirUnaryOp::Not,
                    src,
                    ..
                } => f.types[src.index()] == crate::mir::MirTy::Bool,
                I::Unary {
                    op: MirUnaryOp::Neg,
                    src,
                    ..
                } => constants.contains(src),
                I::Bin {
                    op: MirBinOp::BitAnd | MirBinOp::BitOr | MirBinOp::Xor | MirBinOp::Shl | MirBinOp::Shr,
                    ..
                } => true,
                I::HostInvoke {
                    native_id,
                    args,
                    dest_hi: None,
                    ..
                } => match *native_id {
                    common::NUM_WRAPPING_ADD_ID | common::NUM_WRAPPING_SUB_ID | common::NUM_WRAPPING_MUL_ID => true,
                    _ if collector => false,
                    common::MEM_LOAD8_ID
                    | common::MEM_LOAD32_ID
                    | common::MEM_LOAD64_ID
                    | common::MEM_STORE8_ID
                    | common::MEM_STORE64_ID
                    | common::MEM_CAS64_ID => true,
                    common::MEM_BUMPS_ID | common::MEM_COUNTERS_ID => alloc,
                    common::MEM_LAYOUT_ID => constants.contains(&args[0]),
                    common::MEM_COPY_ID | common::MEM_HOST_AVAILABLE_ID..=common::MEM_HOST_FREE_ID => bytes,
                    common::MEM_OS_MAP_ID | common::MEM_OS_UNMAP_ID => bytes || stack,
                    common::MEM_OS_PROTECT_ID | common::MEM_OS_PAGE_SIZE_ID => stack,
                    _ => false,
                },
                _ => false,
            };
            if !ok && collector {
                return Err(format!("{target} accepts only scalar decisions and wrapping arithmetic"));
            }
            if !ok {
                return Err(format!(
                    "unsupported operation in allocator hook {}. Use raw word operations and wrapping arithmetic",
                    f.name
                ));
            }
        }
        if !matches!(
            b.term,
            Some(Terminator::Jump { .. } | Terminator::Br { .. } | Terminator::Return { .. })
        ) {
            return Err(format!("unsupported control flow in allocator hook {}", f.name));
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_selection_uses_sealed_capabilities_and_rejects_drift() {
        let src = include_str!("prelude/mem.coil");
        let profiles = builtin_profiles(src).unwrap();
        assert_eq!(profiles.iter().map(|p| p.0).collect::<Vec<_>>(), MemoryStrategy::ALL);
        assert_eq!(bootstrap_memory_capabilities(MemoryStrategy::NoFree).values(), [false; 5]);
        for profile in MemoryStrategy::ALL {
            assert_eq!(builtin(profile.name()), Ok(profile));
        }
        assert_eq!(builtin("absent"), MemoryStrategy::parse("absent"));
        let head = src.find("impl Strategy for NoFree").unwrap();
        let changed = src[..head].to_owned() + &src[head..].replacen("return false;", "return true;", 1);
        assert!(builtin_profiles(&changed).is_err());
        let duplicate = format!("{src}\nimpl Strategy for NoFree {{}}");
        assert!(builtin_profiles(&duplicate).is_err());
        assert!(builtin_profiles(&src.replace("#[memory_strategy(none)]", "")).is_err());
        assert!(builtin_profiles(&src.replace("memory_strategy(none)", "memory_strategy(gc)")).is_err());
    }

    #[test]
    fn embedded_policies_match_the_runtime() {
        let ast = parser::Pratt::default().parse(include_str!("prelude/mem.coil")).unwrap();
        let E::Program(items) = ast.1.as_ref() else { unreachable!() };
        let mut policies = Vec::new();
        for item in items {
            if let E::TypeClassImpl { class: "Strategy", args, methods, .. } = item.1.as_ref() {
                let (profile, _) = policy(methods).unwrap();
                assert_eq!(args[0].1.to_string(), profile.type_name());
                policies.push(profile);
            }
        }
        assert_eq!(policies, MemoryStrategy::ALL);
    }
}

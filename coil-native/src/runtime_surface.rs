//! What an AOT object still needs from the Rust runtime (`coil package
//! --runtime coil`, docs/internals/coil-runtime-aot.md).
//!
//! The object names each runtime entry it calls as an undefined symbol in
//! the runtime's namespace (`coil_native_*` helpers, `coil_host_group_*`
//! host tables, `coil_rt_main`). Every helper is declared in every object,
//! so only symbols a relocation reaches count. Each one is attributed to
//! the body whose code holds the relocation.
use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget, SymbolKind};
use std::collections::{BTreeMap, BTreeSet};

/// A runtime symbol, with the bodies that reach it (`<startup>` for code
/// outside any body, `<host table>` for a data section's reference).
pub type Surface = BTreeMap<String, BTreeSet<String>>;

/// The Rust runtime's namespace. A Coil definition with the same name
/// in the object is not an import and never shows here.
pub fn is_runtime_symbol(name: &str) -> bool {
    name.starts_with("coil_native_") || name.starts_with("coil_host_group_") || name.starts_with("coil_rt_")
}

/// The runtime symbols `bytes` (an object `aot_object` wrote) still
/// imports. `names[i]` names body `i`, for the `coil_impl_i`,
/// `coil_entry_i` and `coil_pad_i` symbols that hold its code.
pub fn runtime_imports(bytes: &[u8], names: &[&str]) -> Result<Surface, String> {
    let file = object::File::parse(bytes).map_err(|e| format!("cannot read the AOT object: {e}"))?;
    let strip = |n: &str| -> String {
        // Mach-O prefixes C symbols with `_`.
        match file.format() {
            object::BinaryFormat::MachO => n.strip_prefix('_').unwrap_or(n).to_string(),
            _ => n.to_string(),
        }
    };
    // Code symbols by section, sorted by address, to find which function
    // a relocation sits in.
    let mut code: BTreeMap<usize, Vec<(u64, String)>> = BTreeMap::new();
    for sym in file.symbols() {
        if let (Some(section), SymbolKind::Text) = (sym.section_index(), sym.kind()) {
            let name = strip(sym.name().unwrap_or_default());
            code.entry(section.0).or_default().push((sym.address(), body_of(&name, names)));
        }
    }
    for list in code.values_mut() {
        list.sort();
    }
    let mut surface = Surface::new();
    for section in file.sections() {
        let owners = code.get(&section.index().0);
        for (offset, reloc) in section.relocations() {
            let RelocationTarget::Symbol(index) = reloc.target() else {
                continue;
            };
            let Ok(sym) = file.symbol_by_index(index) else { continue };
            if !sym.is_undefined() {
                continue;
            }
            let name = strip(sym.name().unwrap_or_default());
            if !is_runtime_symbol(&name) {
                continue;
            }
            let at = section.address() + offset;
            let owner = match owners {
                Some(list) => list
                    .iter()
                    .rev()
                    .find(|(addr, _)| *addr <= at)
                    .map_or_else(|| "<startup>".to_string(), |(_, owner)| owner.clone()),
                // A data section: the host call tables.
                None => "<host table>".to_string(),
            };
            surface.entry(name).or_default().insert(owner);
        }
    }
    Ok(surface)
}

pub(crate) fn body_of(symbol: &str, names: &[&str]) -> String {
    for prefix in ["coil_impl_", "coil_entry_", "coil_pad_"] {
        if let Some(i) = symbol.strip_prefix(prefix).and_then(|i| i.parse::<usize>().ok())
            && let Some(name) = names.get(i)
        {
            return (*name).to_string();
        }
    }
    symbol.to_string()
}

/// `surface` as the lines of a report: each symbol with up to `shown`
/// of the bodies that reach it.
pub fn report(surface: &Surface, shown: usize) -> String {
    let mut out = String::new();
    for (symbol, bodies) in surface {
        let mut names: Vec<_> = bodies.iter().map(String::as_str).take(shown).collect();
        if bodies.len() > shown {
            names.push("...");
        }
        out.push_str(&format!("  {symbol} (in {})\n", names.join(", ")));
    }
    out
}

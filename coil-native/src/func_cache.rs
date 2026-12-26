//! Compiled functions kept across programs. Most of what a small program
//! compiles is the runtime's, and an edited program is mostly the one before
//! it: [`FuncCache`] keeps the machine code of each function under a digest
//! of its Cranelift IR and the target's flags, which is all it depends on.
//! What the code names is not in either: a function's own table of names
//! says which function of this module each reference is.
//!
//! A function of the runtime takes small ones in place before it compiles
//! ([`RtBodies`]), which costs as much as reading the result back. So its
//! key covers what it was lowered to and every body it may take, each with
//! the symbols it names, and what is kept names symbols
//! ([`FuncCache::get_named`]).

use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::{Mutex, PoisonError};

use cranelift_codegen::incremental_cache::{compute_cache_key, serialize_compiled, try_finish_recompile};
use cranelift_codegen::ir::instructions::CallInfo;
use cranelift_codegen::ir::{ExternalName, Function};
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::{CompiledCode, CompiledCodeStencil};
use cranelift_module::{FuncId, FuncOrDataId, ModuleDeclarations, ModuleReloc, ModuleRelocTarget};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use sha2::{Digest, Sha256};

use crate::RtBodies;
use crate::image::{Func, Reader, Writer, read_reloc, write_reloc};

/// The start of the encoded form. Bump its last byte with the encoding.
const MAGIC: &[u8; 8] = b"COILFUN\x01";

/// Kept functions together stay under this: one program's fit many times.
const MAX_BYTES: usize = 24 << 20;

const KEY: usize = 32;

/// Where the functions start: after the magic and a sha256 of the rest.
const START: usize = MAGIC.len() + KEY;

type Key = [u8; KEY];

/// The kept functions, and what one compile made of them.
#[derive(Default)]
pub struct FuncCache {
    bytes: Vec<u8>,
    /// Where each kept function is in `bytes`, as written.
    kept: HashMap<Key, Range<usize>>,
    order: Vec<Key>,
    run: Mutex<Run>,
}

#[derive(Default)]
struct Run {
    used: HashSet<Key>,
    /// In the order the compiling threads finished them.
    made: HashMap<Key, Vec<u8>>,
}

impl FuncCache {
    /// What [`FuncCache::encode`] wrote; nothing of it when it is damaged,
    /// which its digest tells.
    pub fn decode(bytes: Vec<u8>) -> Self {
        let Some((order, kept)) = index(&bytes) else { return Self::default() };
        Self { bytes, kept, order, run: Mutex::default() }
    }

    /// The functions to keep: this compile's first, then older ones while
    /// there is room. `None` when this compile made no new one.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let run = &*self.run.lock().unwrap_or_else(PoisonError::into_inner);
        if run.made.is_empty() {
            return None;
        }
        let mut made: Vec<(&Key, &[u8])> = run.made.iter().map(|(k, v)| (k, v.as_slice())).collect();
        made.sort_unstable_by_key(|&(k, _)| k);
        let old = |used: bool| self.order.iter().filter(move |k| run.used.contains(*k) == used && !run.made.contains_key(*k)).map(|k| (k, &self.bytes[self.kept[k].clone()]));
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&[0; KEY]);
        for (key, code) in old(true).chain(made).chain(old(false)) {
            if out.len() + KEY + 4 + code.len() > MAX_BYTES {
                break;
            }
            out.extend_from_slice(key);
            out.extend_from_slice(&(code.len() as u32).to_le_bytes());
            out.extend_from_slice(code);
        }
        let digest = Sha256::digest(&out[START..]);
        out[MAGIC.len()..START].copy_from_slice(&digest);
        Some(out)
    }

    /// How many functions this compile took from the cache, and how many it
    /// had to compile.
    pub fn counts(&self) -> (usize, usize) {
        let run = self.run.lock().unwrap_or_else(PoisonError::into_inner);
        (run.used.len(), run.made.len())
    }
}

/// The kept functions as one compile looks for them.
#[derive(Clone, Copy)]
pub(crate) struct Kept<'a> {
    pub(crate) cache: &'a FuncCache,
    /// The module's symbols, once it declares no more, and
    /// [`target_digest`]: what the runtime's functions need.
    pub(crate) named: Option<(&'a ModuleDeclarations, &'a Key)>,
}

/// What of `isa` changes code.
pub(crate) fn target_digest(isa: &dyn TargetIsa) -> Key {
    let mut feed = Feed::default();
    (isa.name(), isa.triple(), isa.flags(), isa.isa_flags_hash_key()).hash(&mut feed);
    cranelift_codegen::VERSION.hash(&mut feed);
    Sha256::digest(&feed.0).into()
}

/// The key of `func` as it comes to the optimizer. One that is not `plain`
/// has a pass of this crate's after that, which the key says too.
pub(crate) fn key(isa: &dyn TargetIsa, func: &Function, plain: bool) -> Key {
    let mut h = Sha256::new();
    h.update([u8::from(plain)]);
    // Its bytes are only to be had as text.
    h.update(compute_cache_key(isa, func).to_string());
    h.finalize().into()
}

/// The symbol of function or data object `index`.
fn symbol(decls: &ModuleDeclarations, namespace: u32, index: u32) -> Option<&str> {
    match namespace {
        0 => decls.get_function_decl(FuncId::from_u32(index)).name.as_deref(),
        1 => decls.get_data_decl(cranelift_module::DataId::from_u32(index)).name.as_deref(),
        _ => None,
    }
}

/// What a [`Hash`] writes, for one digest of it all: a function writes some
/// thousand words.
#[derive(Default)]
struct Feed(Vec<u8>);

impl Hasher for Feed {
    fn write(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }
    fn finish(&self) -> u64 {
        0
    }
}

/// What `func` is, with the symbols it names. `None` when one has none.
fn digest(func: &Function, decls: &ModuleDeclarations) -> Option<Key> {
    let mut h = Feed(Vec::with_capacity(64 << 10));
    func.stencil.hash(&mut h);
    for name in func.params.user_named_funcs().values() {
        let symbol = symbol(decls, name.namespace, name.index)?;
        (name.namespace, symbol).hash(&mut h);
    }
    Some(Sha256::digest(&h.0).into())
}

/// The functions `func` calls, which may be taken in place.
fn called(func: &Function) -> Vec<FuncId> {
    let mut calls: Vec<FuncId> = Vec::new();
    for inst in func.layout.blocks().flat_map(|b| func.layout.block_insts(b)) {
        if let CallInfo::Direct(f, _) | CallInfo::DirectWithSig(f, ..) = func.dfg.insts[inst].analyze_call(&func.dfg.value_lists, &func.dfg.exception_tables)
            && let ExternalName::User(n) = &func.dfg.ext_funcs[f].name
            && let name = &func.params.user_named_funcs()[*n]
            && name.namespace == 0
        {
            calls.push(FuncId::from_u32(name.index));
        }
    }
    calls.sort_unstable();
    calls.dedup();
    calls
}

/// A body a call may take in place, for the keys of what calls it.
pub(crate) struct Callee {
    digest: Option<Key>,
    calls: Vec<FuncId>,
}

/// The key of runtime function `func`, before it takes any of `bodies` in
/// place, up to `budget` instructions of them. `None` when it cannot have
/// one.
pub(crate) fn runtime_key(func: &Function, bodies: &RtBodies, budget: usize, target: &Key, decls: &ModuleDeclarations) -> Option<Key> {
    let mut h = Sha256::new();
    h.update(b"runtime");
    h.update((budget as u64).to_le_bytes());
    h.update(target);
    h.update(digest(func, decls)?);
    let mut seen = HashSet::default();
    let mut next = called(func);
    while let Some(id) = next.pop() {
        let Some(body) = bodies.get(&id).filter(|_| seen.insert(id)) else { continue };
        let callee = body.callee.get_or_init(|| Callee { digest: digest(&body.func, decls), calls: called(&body.func) });
        h.update(callee.digest?);
        next.extend_from_slice(&callee.calls);
    }
    Some(h.finalize().into())
}

impl FuncCache {
    /// The function kept under `key` ([`runtime_key`]), as `id` of the
    /// module with `decls`. `None` too when that lacks a symbol it names.
    pub(crate) fn get_named(&self, key: &Key, id: FuncId, decls: &ModuleDeclarations) -> Option<Func> {
        let code = self.get(key)?;
        let mut r = Reader { bytes: code, at: 0 };
        let names = (0..r.len().ok()?).map(|_| decls.get_name(&r.text().ok()?)).collect::<Option<Vec<_>>>()?;
        let align = r.u64().ok()?;
        let bytes = r.bytes().ok()?.to_vec();
        let count = r.len().ok()?;
        let mut relocs = Vec::with_capacity(count);
        for _ in 0..count {
            let mut reloc = read_reloc(&mut r, true).ok()?;
            reloc.name = match reloc.name {
                ModuleRelocTarget::User { namespace, index } => match (namespace, names.get(index as usize)?) {
                    (0, FuncOrDataId::Func(f)) => ModuleRelocTarget::user(0, f.as_u32()),
                    (1, FuncOrDataId::Data(d)) => ModuleRelocTarget::user(1, d.as_u32()),
                    _ => return None,
                },
                // Into its own code.
                ModuleRelocTarget::FunctionOffset(_, at) => ModuleRelocTarget::FunctionOffset(id, at),
                other => other,
            };
            relocs.push(reloc);
        }
        Some(Func::raw(id, align, bytes, relocs))
    }

    /// Keep `func` under `key`, unless it names what no symbol says.
    pub(crate) fn insert_named(&self, key: &Key, func: &Func, decls: &ModuleDeclarations) {
        if let Some(code) = encode_named(func, decls) {
            self.insert(key, code);
        }
    }
}

fn encode_named(func: &Func, decls: &ModuleDeclarations) -> Option<Vec<u8>> {
    let mut names: Vec<(u32, u32)> = Vec::new();
    let mut relocs = Writer::default();
    for r in &func.relocs {
        let name = match r.name {
            ModuleRelocTarget::User { namespace, index } => {
                let at = names.iter().position(|&n| n == (namespace, index)).unwrap_or_else(|| {
                    names.push((namespace, index));
                    names.len() - 1
                });
                ModuleRelocTarget::user(namespace, at as u32)
            }
            ModuleRelocTarget::FunctionOffset(id, _) if id != func.id => return None,
            ref other => other.clone(),
        };
        write_reloc(&mut relocs, &ModuleReloc { offset: r.offset, kind: r.kind, addend: r.addend, name }, true)?;
    }
    let mut w = Writer::default();
    w.len(names.len());
    for (namespace, index) in names {
        w.bytes(symbol(decls, namespace, index)?.as_bytes());
    }
    w.u64(func.align);
    w.bytes(&func.bytes);
    w.len(func.relocs.len());
    w.0.extend_from_slice(&relocs.0);
    Some(w.0)
}

type Index = (Vec<Key>, HashMap<Key, Range<usize>>);

fn index(bytes: &[u8]) -> Option<Index> {
    let digest = Sha256::digest(bytes.get(START..)?);
    if bytes[..MAGIC.len()] != *MAGIC || bytes[MAGIC.len()..START] != *digest {
        return None;
    }
    let mut at = START;
    let (mut order, mut kept) = (Vec::new(), HashMap::default());
    while at < bytes.len() {
        let key: Key = bytes.get(at..at + KEY)?.try_into().ok()?;
        let len = u32::from_le_bytes(bytes.get(at + KEY..at + KEY + 4)?.try_into().ok()?) as usize;
        let code = at + KEY + 4..at + KEY + 4 + len;
        bytes.get(code.clone())?;
        at = code.end;
        if kept.insert(key, code).is_none() {
            order.push(key);
        }
    }
    Some((order, kept))
}

impl FuncCache {
    /// The code kept under `key` ([`key`]), for `func`.
    pub(crate) fn get_code(&self, key: &Key, func: &Function) -> Option<CompiledCode> {
        try_finish_recompile(func, self.get(key)?).ok()
    }

    /// Keep `code` under `key` ([`key`]), and hand it back.
    pub(crate) fn insert_code(&self, key: &Key, code: CompiledCodeStencil) -> CompiledCodeStencil {
        let (code, bytes) = serialize_compiled(code);
        if let Ok(bytes) = bytes {
            self.insert(key, bytes);
        }
        code
    }

    fn get(&self, key: &Key) -> Option<&[u8]> {
        let code = self.bytes.get(self.kept.get(key)?.clone())?;
        self.run.lock().unwrap_or_else(PoisonError::into_inner).used.insert(*key);
        Some(code)
    }

    /// Also after a kept one that did not read back: the new one stands.
    fn insert(&self, key: &Key, code: Vec<u8>) {
        let mut run = self.run.lock().unwrap_or_else(PoisonError::into_inner);
        run.used.remove(key);
        run.made.insert(*key, code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(entries: &[(u8, &[u8])], from: &FuncCache) -> FuncCache {
        for &(k, code) in entries {
            from.insert(&[k; KEY], code.to_vec());
        }
        FuncCache::decode(from.encode().expect("new functions"))
    }

    #[test]
    fn keeps_what_it_was_given() {
        let kept = cache(&[(1, b"one"), (2, b"")], &FuncCache::default());
        assert_eq!(kept.get(&[1; KEY]), Some(&b"one"[..]));
        assert_eq!(kept.get(&[2; KEY]), Some(&b""[..]));
        assert_eq!(kept.get(&[3; KEY]), None);
        assert_eq!(kept.counts(), (2, 0));
        assert_eq!(kept.encode(), None, "nothing new to write");
    }

    #[test]
    fn a_new_one_replaces_one_that_does_not_read_back() {
        let kept = cache(&[(1, b"bad"), (2, b"two")], &FuncCache::default());
        assert!(kept.get(&[1; KEY]).is_some());
        let kept = cache(&[(1, b"good")], &kept);
        assert_eq!(kept.get(&[1; KEY]), Some(&b"good"[..]));
        assert_eq!(kept.get(&[2; KEY]), Some(&b"two"[..]));
    }

    #[test]
    fn the_least_recently_used_go_first() {
        let big = vec![7; MAX_BYTES / 2 - 100];
        let kept = cache(&[(1, &big), (2, &big)], &FuncCache::default());
        assert!(kept.get(&[2; KEY]).is_some());
        let kept = cache(&[(3, b"new")], &kept);
        assert!(kept.get(&[2; KEY]).is_some() && kept.get(&[3; KEY]).is_some());
        let kept = cache(&[(4, &big)], &kept);
        assert!(kept.get(&[1; KEY]).is_none(), "no room for it");
        assert!(kept.get(&[4; KEY]).is_some());
    }

    #[test]
    fn a_damaged_file_holds_nothing() {
        let good = cache(&[(1, b"one")], &FuncCache::default()).bytes;
        let mut changed = good.clone();
        *changed.last_mut().unwrap() ^= 1;
        for bad in [&changed, &good[..good.len() - 1], &good[..MAGIC.len() + 5], b"", b"something else"] {
            assert_eq!(FuncCache::decode(bad.to_vec()).get(&[1; KEY]), None);
        }
    }
}

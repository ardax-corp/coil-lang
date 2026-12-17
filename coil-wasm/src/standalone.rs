//! Compiled code as a module of its own, for a runtime that is already
//! running: `coil` built for wasm (the playground's compiler) compiles a
//! program's bodies into a module that imports the runtime's memory,
//! function table, shadow stack pointer and `coil_native_*` helpers, and
//! the host instantiates it beside the running module
//! (`docs/internals/wasm.md`, "Compiled code in the playground"). Its entry
//! functions go into the table at the index the host gives as
//! `env.table_base`; the runtime then enters them as it enters a package's.
//!
//! Imports, in this order: `env.memory`, `env.__indirect_function_table`,
//! the globals `env.__stack_pointer` (mutable `i32`) and `env.table_base`
//! (`i32`), then the functions: every helper of [`crate::emit::HELPERS`]
//! as `env.<name>`, and each host native called straight as
//! `direct.<function table index>` (the host passes the table's function
//! at that index).

use std::collections::HashMap;

use compiler::native_mir::NativeBody;
use machine::native::NativeSite;

use crate::enc::{self, uleb};
use crate::{FuncType, Globals, STACK_BUDGET, emit, env_from_abi, lower_all};

/// What [`compile_standalone`] made.
pub struct Standalone {
    /// The module, for the host to instantiate.
    pub module: Vec<u8>,
    /// Each compiled body's `(entry id, k)`: its entry is element `k` of
    /// the module's segment, at `table_base + k` of the function table.
    pub entries: Vec<(u32, u32)>,
    /// The panic sites compiled code names, by index.
    pub sites: Vec<NativeSite>,
    /// The data compiled code reads at `data_at` (`u64` words): more than
    /// the room given means compile again with more.
    pub data: Vec<u64>,
    /// Bodies left to the interpreter, with why.
    pub refused: Vec<(String, String)>,
}

/// Compile `bodies` (with their entry ids, `pcs`) for the running runtime:
/// `abi` is its `machine::native::WASM_ABI`, `direct` its host natives
/// called straight (`(id, function table index)`), and `data_at` where
/// the host keeps the data compiled code reads.
pub fn compile_standalone(bodies: &[NativeBody], pcs: &HashMap<String, u32>, abi: &[u32], direct: &[(u16, u32)], data_at: u32, custom_strategy: bool) -> Result<Standalone, String> {
    let helpers: HashMap<&'static str, u32> = emit::HELPERS.iter().enumerate().map(|(i, h)| (h.0, i as u32)).collect();
    let n_helpers = emit::HELPERS.len() as u32;
    let direct_funcs: HashMap<u16, u32> = direct.iter().enumerate().map(|(k, &(id, _))| (id, n_helpers + k as u32)).collect();
    let n_imports = n_helpers + direct.len() as u32;
    // Globals: the stack pointer (0) and the table base (1) are imported,
    // the stack budget (2) is the module's.
    let mut env = env_from_abi(abi, helpers, direct_funcs, Globals { custom_strategy, fold_mul: n_imports, depth: 2, sp: 0, data_at })?;
    let l = lower_all(&mut env, bodies, pcs);

    let mut types: Vec<FuncType> = Vec::new();
    let mut type_of = |t: FuncType| -> u32 {
        match types.iter().position(|x| *x == t) {
            Some(i) => i as u32,
            None => {
                types.push(t);
                (types.len() - 1) as u32
            }
        }
    };
    let helper_tys: Vec<u32> = emit::HELPERS.iter().map(|&(_, p, r)| type_of(FuncType { params: p.to_vec(), results: r.to_vec() })).collect();
    let direct_ty = type_of(FuncType { params: vec![enc::I32, enc::I32, enc::I32], results: vec![enc::I64] });
    let entry_ty = type_of(FuncType { params: vec![enc::I32, enc::I32], results: vec![enc::I64] });
    let fold_ty = type_of(FuncType { params: vec![enc::I64, enc::I64], results: vec![enc::I64] });
    let mut funcs = vec![(fold_ty, emit::fold_mul_body())];
    let mut elems = Vec::new();
    let mut entries = Vec::new();
    for (i, code) in l.funcs {
        let (b, c) = (&bodies[i], &l.callees[i]);
        let func = c.func.expect("a compiled body has a function");
        funcs.push((type_of(emit::body_type(c.params, c.words)), code));
        funcs.push((entry_ty, emit::entry_body(&env, &b.mir, func)));
        entries.push((c.pc.expect("a compiled body has an entry id"), elems.len() as u32));
        elems.push(func + 1);
    }

    let mut out = b"\0asm\x01\0\0\0".to_vec();
    let mut b = Vec::new();
    uleb(&mut b, types.len() as u64);
    for t in &types {
        b.push(0x60);
        uleb(&mut b, t.params.len() as u64);
        b.extend_from_slice(&t.params);
        uleb(&mut b, t.results.len() as u64);
        b.extend_from_slice(&t.results);
    }
    enc::section(&mut out, 1, &b);

    let mut b = Vec::new();
    let name = |b: &mut Vec<u8>, s: &str| {
        uleb(b, s.len() as u64);
        b.extend_from_slice(s.as_bytes());
    };
    uleb(&mut b, 4 + u64::from(n_imports));
    name(&mut b, "env");
    name(&mut b, "memory");
    b.extend_from_slice(&[0x02, 0x00, 0x01]);
    name(&mut b, "env");
    name(&mut b, "__indirect_function_table");
    b.extend_from_slice(&[0x01, 0x70, 0x00, 0x00]);
    name(&mut b, "env");
    name(&mut b, "__stack_pointer");
    b.extend_from_slice(&[0x03, enc::I32, 0x01]);
    name(&mut b, "env");
    name(&mut b, "table_base");
    b.extend_from_slice(&[0x03, enc::I32, 0x00]);
    for (&(h, _, _), &t) in emit::HELPERS.iter().zip(&helper_tys) {
        name(&mut b, "env");
        name(&mut b, h);
        b.push(0x00);
        uleb(&mut b, u64::from(t));
    }
    for &(_, index) in direct {
        name(&mut b, "direct");
        name(&mut b, &index.to_string());
        b.push(0x00);
        uleb(&mut b, u64::from(direct_ty));
    }
    enc::section(&mut out, 2, &b);

    let mut b = Vec::new();
    uleb(&mut b, funcs.len() as u64);
    for (t, _) in &funcs {
        uleb(&mut b, u64::from(*t));
    }
    enc::section(&mut out, 3, &b);

    // The stack budget.
    let mut b = vec![1, enc::I32, 1, 0x41];
    enc::sleb(&mut b, i64::from(STACK_BUDGET));
    b.push(0x0b);
    enc::section(&mut out, 6, &b);

    // The entries, at `table_base` of the runtime's table.
    let mut b = vec![1, 0x00, 0x23, 0x01, 0x0b];
    uleb(&mut b, elems.len() as u64);
    for &f in &elems {
        uleb(&mut b, u64::from(f));
    }
    enc::section(&mut out, 9, &b);

    let mut b = Vec::new();
    uleb(&mut b, funcs.len() as u64);
    for (_, code) in &funcs {
        uleb(&mut b, code.len() as u64);
        b.extend_from_slice(code);
    }
    enc::section(&mut out, 10, &b);

    let refused = bodies.iter().zip(l.refused).filter_map(|(b, why)| why.map(|w| (b.name.clone(), w))).collect();
    Ok(Standalone { module: out, entries, sites: l.sites, data: l.data, refused })
}

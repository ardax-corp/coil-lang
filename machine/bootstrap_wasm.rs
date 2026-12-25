//! Relocatable wasm32 object for the pre-program heap. These functions
//! use only integer locals and one imported raw primitive. The linker's
//! symbol table and call relocations follow the WebAssembly linking ABI.
use super::*;
use ar_archive_writer::{
    ArchiveKind, DEFAULT_OBJECT_READER, NewArchiveMember, ObjectReader, write_archive_to_stream,
};
use enc::*;

#[allow(dead_code)]
#[path = "../coil-wasm/src/enc.rs"]
mod enc;

fn string(dst: &mut Vec<u8>, s: &str) {
    uleb(dst, s.len() as u64);
    dst.extend(s.bytes());
}

// The private planners share the bootstrap calling convention but
// have no program strategy index. Keep the object and archive in sync.
fn bootstrap_symbols() -> impl Iterator<Item = String> {
    crate::bootstrap_hooks()
        .map(|name| format!("coil_bootstrap_{}", name.strip_prefix("mem::slab::").unwrap()))
        .chain(PRIVATE_PLANS.map(|(_, symbol)| format!("coil_bootstrap_{symbol}")))
        .chain(IO_REACTOR_HOOKS.map(|name| format!("coil_bootstrap_io_reactor_{name}")))
        .chain(TASK_PARK_HOOKS.map(|name| format!("coil_bootstrap_task_park_{name}")))
}

// `runtime`: the `io::reactor` hooks, then the `task::park` ones.
pub fn emit(hooks: &[&MirFunc], plans: &[&MirFunc], runtime: &[&MirFunc], out: &std::path::Path) {
    assert_eq!(hooks.len(), crate::bootstrap_hooks().count());
    assert_eq!(plans.len(), PRIVATE_PLANS.len());
    assert_eq!(runtime.len(), IO_REACTOR_HOOKS.len() + TASK_PARK_HOOKS.len());
    let funcs = hooks.iter().chain(plans).chain(runtime).copied();
    let count = hooks.len() + plans.len() + runtime.len();
    let mut obj = b"\0asm\x01\0\0\0".to_vec();
    // Import (ctx, id, a, b, c, atomic) and hook (ctx, a, b).
    section(
        &mut obj,
        1,
        &[
            2, 0x60, 6, I32, I64, I64, I64, I64, I64, 1, I64, 0x60, 3, I32, I64, I64, 1, I64,
        ],
    );
    let mut imports = vec![1];
    string(&mut imports, "env");
    string(&mut imports, "coil_bootstrap_primitive");
    imports.extend([0, 0]);
    section(&mut obj, 2, &imports);
    let mut declarations = Vec::new();
    uleb(&mut declarations, count as u64);
    declarations.extend(std::iter::repeat_n(1, count));
    section(&mut obj, 3, &declarations);

    let mut symbols = Vec::new();
    uleb(&mut symbols, 1 + count as u64);
    symbols.extend([0, 0x10, 0]); // undefined function, import zero
    let mut bodies = Vec::new();
    uleb(&mut bodies, count as u64);
    let mut calls = Vec::new();
    for (i, (f, name)) in funcs.zip(bootstrap_symbols()).enumerate() {
        symbols.extend([0, 0]); // defined function
        uleb(&mut symbols, i as u64 + 1);
        string(&mut symbols, &name);
        let (body, offsets) = function(f);
        uleb(&mut bodies, body.len() as u64);
        calls.extend(offsets.into_iter().map(|pos| pos + bodies.len()));
        bodies.extend(body);
    }
    section(&mut obj, 10, &bodies);
    let mut link = Vec::new();
    string(&mut link, "linking");
    link.push(2);
    section(&mut link, 8, &symbols);
    section(&mut obj, 0, &link);
    let mut reloc = Vec::new();
    string(&mut reloc, "reloc.CODE");
    reloc.push(3); // code is section index three
    uleb(&mut reloc, calls.len() as u64);
    for offset in calls {
        reloc.push(0); // R_WASM_FUNCTION_INDEX_LEB
        uleb(&mut reloc, offset as u64);
        reloc.push(0);
    }
    section(&mut obj, 0, &reloc);

    // Cross builds need no external wasm assembler or archiver.
    static READER: ObjectReader = ObjectReader {
        get_symbols: |_, visit| {
            for name in bootstrap_symbols() {
                visit(name.as_bytes())?;
            }
            Ok(true)
        },
        ..DEFAULT_OBJECT_READER
    };
    let member = NewArchiveMember::new(obj, &READER, "slab.o".into());
    let mut file = std::fs::File::create(out.join("libcoil_bootstrap.a")).unwrap();
    write_archive_to_stream(&mut file, &[member], ArchiveKind::Gnu, false, None).unwrap();
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=coil_bootstrap");
}

fn function(f: &MirFunc) -> (Vec<u8>, Vec<usize>) {
    let mut c = Code::default();
    let mut calls = Vec::new();
    let atomic = matches!(
        f.name.as_str(),
        "mem::slab::chunk_of" | "mem::slab::publish" | "mem::slab::unlink_chunk"
    );
    // Three parameters, a block selector, then one i64 per MIR value.
    const PC: u32 = 3;
    let reg = |i: usize| 4 + i as u32;
    c.b.extend([2, 1, I32]);
    uleb(&mut c.b, f.types.len() as u64);
    c.b.push(I64);
    for (i, p) in f.params.iter().enumerate() {
        c.local_get(i as u32 + 1).local_set(reg(p.index()));
    }
    c.i32_const(f.entry.index() as i32).local_set(PC).loop_();
    let n = f.blocks.len() as u32;
    for _ in 0..n {
        c.block();
    }
    c.local_get(PC).br_table(&(0..n).collect::<Vec<_>>(), n);
    for (i, bb) in f.blocks.iter().enumerate() {
        c.end();
        for inst in &bb.insts {
            let dst = match inst {
                MirInst::Probe { .. } | MirInst::Phi { .. } => continue,
                MirInst::Const {
                    dest,
                    c: MirConst::I64(x),
                } => {
                    c.i64_const(*x);
                    dest
                }
                MirInst::Const {
                    dest,
                    c: MirConst::Bool(x),
                } => {
                    c.i64_const(i64::from(*x));
                    dest
                }
                MirInst::Unary {
                    dest,
                    op: MirUnaryOp::Not,
                    src,
                } => {
                    c.local_get(reg(src.index())).i64_const(1).raw(I64_XOR);
                    dest
                }
                MirInst::Unary {
                    dest,
                    op: MirUnaryOp::Neg,
                    src,
                } => {
                    c.i64_const(0).local_get(reg(src.index())).raw(I64_SUB);
                    dest
                }
                MirInst::Bin {
                    dest, op, lhs, rhs, ..
                } => {
                    use native_mir::MirBinOp::*;
                    c.local_get(reg(lhs.index()))
                        .local_get(reg(rhs.index()))
                        .raw(match op {
                            BitAnd => I64_AND,
                            BitOr => I64_OR,
                            Xor => I64_XOR,
                            Shl => I64_SHL,
                            Shr => 0x87, // i64.shr_s
                            _ => panic!("unsupported {op:?}"),
                        });
                    dest
                }
                MirInst::Select {
                    dest, cond, then, els, ..
                } => {
                    c.local_get(reg(then.index()))
                        .local_get(reg(els.index()))
                        .local_get(reg(cond.index()))
                        .raw(I32_WRAP_I64)
                        .raw(SELECT);
                    dest
                }
                MirInst::Cmp {
                    dest, op, lhs, rhs, ..
                } => {
                    use native_mir::MirCmpOp::*;
                    c.local_get(reg(lhs.index()))
                        .local_get(reg(rhs.index()))
                        .raw(match op {
                            Eq => I64_EQ,
                            Ne => I64_NE,
                            Lt => I64_LT_S,
                            Le => I64_LE_S,
                            Gt => I64_GT_S,
                            Ge => I64_GE_S,
                            ULt => I64_LT_U,
                            ULe => I64_LE_U,
                            UGt => I64_GT_U,
                            UGe => I64_GE_U,
                        })
                        .raw(I64_EXTEND_I32_U);
                    dest
                }
                MirInst::HostInvoke {
                    dest,
                    native_id,
                    args,
                    ..
                } => {
                    assert!(args.len() <= 3);
                    c.local_get(0).i64_const(i64::from(*native_id));
                    for v in args {
                        c.local_get(reg(v.index()));
                    }
                    for _ in args.len()..3 {
                        c.i64_const(0);
                    }
                    c.i64_const(i64::from(atomic)).raw(0x10);
                    calls.push(c.b.len());
                    c.b.extend([0x80, 0x80, 0x80, 0x80, 0]);
                    dest
                }
                _ => panic!("unsupported {inst:?}"),
            };
            c.local_set(reg(dst.index()));
        }
        let edge = |c: &mut Code, j: usize| {
            // Push every incoming value before committing parallel moves.
            let insts = &f.blocks[j].insts;
            for inst in insts {
                if let MirInst::Phi { args, .. } = inst {
                    let (_, v) = args
                        .iter()
                        .find(|(from, _)| from.index() == i)
                        .expect("phi edge");
                    c.local_get(reg(v.index()));
                }
            }
            for inst in insts.iter().rev() {
                if let MirInst::Phi { dest, .. } = inst {
                    c.local_set(reg(dest.index()));
                }
            }
            c.i32_const(j as i32).local_set(PC);
        };
        match bb.term.as_ref().unwrap() {
            Terminator::Jump { dest } => edge(&mut c, dest.index()),
            Terminator::Br {
                cond,
                taken,
                not_taken,
            } => {
                c.local_get(reg(cond.index())).raw(I32_WRAP_I64).if_();
                edge(&mut c, taken.index());
                c.else_();
                edge(&mut c, not_taken.index());
                c.end();
            }
            Terminator::Return { lo, .. } => {
                c.local_get(reg(lo.unwrap().index())).ret();
                continue;
            }
            other => panic!("unsupported {other:?}"),
        }
        c.br(n - 1 - i as u32);
    }
    c.end().unreachable().end();
    (c.b, calls)
}

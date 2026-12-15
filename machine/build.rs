//! Compile the reserved Coil slab at build time. The bootstrap heap has
//! neither a program nor a JIT. Emit the restricted, allocation-free MIR
//! as target Rust so the same bodies also work when cross-compiling WASI.
use compiler::native_mir::{self, MirConst, MirFunc, MirInst, MirUnaryOp, Terminator};
use std::fmt::Write;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../compiler/src/prelude");
    let bodies = std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(|| {
            native_mir::start_native_capture();
            compiler::Pipeline::new()
                .compile_src("fn main() {}")
                .expect("compile bootstrap slab");
            native_mir::take_native_capture()
        })
        .unwrap()
        .join()
        .unwrap();
    let mut src = String::new();
    for name in common::SLAB_HOOKS {
        let f = &bodies
            .iter()
            .find(|b| b.name == name)
            .unwrap_or_else(|| panic!("missing {name}"))
            .mir;
        emit(&mut src, f, name.strip_prefix("mem_slab::").unwrap());
    }
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("slab.rs"), src).unwrap();
}

fn emit(src: &mut String, f: &MirFunc, name: &str) {
    let atomic = matches!(name, "chunk_of" | "publish" | "unlink_chunk");
    assert_eq!(f.params.len(), 2);
    writeln!(
        src,
        "pub(crate) unsafe extern \"C\" fn {name}(ctx:*const u64,a:u64,b:u64)->u64 {{
        let mut r = [0u64; {}];
        r[{}] = a; r[{}] = b;
        let mut pc = {}usize;
        let mut prev = pc;
        loop {{ match pc {{",
        f.types.len(),
        f.params[0].index(),
        f.params[1].index(),
        f.entry.index()
    )
    .unwrap();
    for (i, bb) in f.blocks.iter().enumerate() {
        writeln!(src, "{i} => {{").unwrap();
        // Evaluate all incoming values before writing any phi destination.
        for inst in &bb.insts {
            if let MirInst::Phi { dest, args, .. } = inst {
                writeln!(src, "let phi{} = match prev {{", dest.index()).unwrap();
                for (from, v) in args {
                    writeln!(src, "{} => r[{}],", from.index(), v.index()).unwrap();
                }
                src.push_str("_ => unreachable!() };\n");
            }
        }
        for inst in &bb.insts {
            let (dst, expr) = match inst {
                MirInst::Probe { .. } => continue,
                MirInst::Phi { dest, .. } => (dest, format!("phi{}", dest.index())),
                MirInst::Const {
                    dest,
                    c: MirConst::I64(k),
                } => (dest, format!("{}u64", *k as u64)),
                MirInst::Const {
                    dest,
                    c: MirConst::Bool(k),
                } => (dest, format!("{}u64", *k as u64)),
                MirInst::Unary {
                    dest,
                    op: MirUnaryOp::Not,
                    src,
                } => (dest, format!("r[{}] ^ 1", src.index())),
                MirInst::Unary {
                    dest,
                    op: MirUnaryOp::Neg,
                    src,
                } => (dest, format!("r[{}].wrapping_neg()", src.index())),
                MirInst::Bin {
                    dest, op, lhs, rhs, ..
                } => {
                    use native_mir::MirBinOp::*;
                    let sym = match op {
                        BitAnd => "&",
                        BitOr => "|",
                        Xor => "^",
                        Shl => "<<",
                        Shr => ">>",
                        _ => panic!("unsupported {op:?} in {name}"),
                    };
                    (
                        dest,
                        format!(
                            "((r[{}] as i64) {sym} (r[{}] as i64)) as u64",
                            lhs.index(),
                            rhs.index()
                        ),
                    )
                }
                MirInst::Cmp {
                    dest, op, lhs, rhs, ..
                } => {
                    use native_mir::MirCmpOp::*;
                    let ty = if matches!(op, ULt | ULe | UGt | UGe) {
                        "u64"
                    } else {
                        "i64"
                    };
                    let sym = match op {
                        Lt | ULt => "<",
                        Le | ULe => "<=",
                        Gt | UGt => ">",
                        Ge | UGe => ">=",
                        Eq => "==",
                        Ne => "!=",
                    };
                    (
                        dest,
                        format!(
                            "((r[{}] as {ty}) {sym} (r[{}] as {ty})) as u64",
                            lhs.index(),
                            rhs.index()
                        ),
                    )
                }
                MirInst::HostInvoke {
                    dest,
                    native_id,
                    args,
                    ..
                } => {
                    assert!(args.len() <= 3);
                    let mut words = ["0".to_string(), "0".to_string(), "0".to_string()];
                    for (word, arg) in words.iter_mut().zip(args) {
                        *word = format!("r[{}]", arg.index());
                    }
                    (
                        dest,
                        format!(
                            "unsafe {{ primitive(ctx,{native_id},[{}],{atomic}) }}",
                            words.join(",")
                        ),
                    )
                }
                _ => panic!("unsupported {inst:?} in {name}"),
            };
            writeln!(src, "r[{}] = {expr};", dst.index()).unwrap();
        }
        src.push_str("prev = pc;\n");
        match bb.term.as_ref().unwrap() {
            Terminator::Jump { dest } => writeln!(src, "pc = {};", dest.index()).unwrap(),
            Terminator::Br {
                cond,
                taken,
                not_taken,
            } => writeln!(
                src,
                "pc = if r[{}]!=0 {{ {} }} else {{ {} }};",
                cond.index(),
                taken.index(),
                not_taken.index()
            )
            .unwrap(),
            Terminator::Return { lo, .. } => {
                writeln!(src, "return r[{}];", lo.unwrap().index()).unwrap()
            }
            other => panic!("unsupported {other:?} in {name}"),
        }
        src.push_str("}\n");
    }
    src.push_str("_ => unreachable!() } } }\n");
}

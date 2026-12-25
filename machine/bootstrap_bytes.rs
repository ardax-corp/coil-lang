//! A fixed, private allocation unit. Its import allowlist never applies to
//! user MIR, dynamic FFI, or any of the strategy and slab hooks.
use super::*;
use cranelift_object::ObjectModule;

#[derive(Clone, Copy)]
pub enum Platform {
    Linux,
    Darwin,
    Windows,
}

pub fn platform(target: &str) -> Option<Platform> {
    match target {
        "x86_64-unknown-linux-gnu"
        | "aarch64-unknown-linux-gnu"
        | "x86_64-unknown-linux-musl"
        | "aarch64-unknown-linux-musl" => Some(Platform::Linux),
        "x86_64-apple-darwin" | "aarch64-apple-darwin" if common::desktop_memory_enabled(target) => {
            Some(Platform::Darwin)
        }
        "x86_64-pc-windows-gnu" if common::desktop_memory_enabled(target) => Some(Platform::Windows),
        "x86_64-pc-windows-msvc"
            if std::env::var("COIL_TEST_WINDOWS_BYTES").as_deref() == Ok("1") =>
        {
            Some(Platform::Windows)
        }
        _ => None,
    }
}

pub fn compile(platform: Platform) -> Vec<native_mir::NativeBody> {
    native_mir::start_native_capture();
    let mut pipeline = compiler::Pipeline::new();
    // Windows reads the out-parameters it hands the system back in place.
    let grants = compiler::HostGrants {
        allow_libc: true,
        allow_memory: vec![String::new()],
        ..Default::default()
    };
    pipeline.set_host_grants(grants);
    // Only raw integer ABI words and the extern binding statics. There is
    // no managed heap in this object, including during process startup.
    pipeline.set_memory(common::MemoryStrategy::NoFree);
    pipeline.set_opt_level(compiler::OptLevel::None);
    pipeline.set_keep_fns_in(Some(std::sync::Arc::new(|p: &str| {
        p.ends_with("<input>.coil")
    })));
    let unix = |pages: &str| {
        let bytes = include_str!("src/memory/bytes_unix64.coil");
        let common = include_str!("src/memory/pages_unix64.coil");
        format!("{bytes}\n{pages}\n{common}")
    };
    let source = match platform {
        Platform::Linux => unix(include_str!("src/memory/pages_linux.coil")),
        Platform::Darwin => unix(include_str!("src/memory/pages_darwin.coil")),
        Platform::Windows => format!(
            "{}\n{}",
            include_str!("src/memory/bytes_windows64.coil"),
            include_str!("src/memory/pages_windows64.coil"),
        ),
    };
    pipeline
        .compile_src(&source)
        .expect("compile system memory provider");
    native_mir::take_native_capture()
}

pub fn emit(module: &mut ObjectModule, platform: Platform, bodies: &[native_mir::NativeBody]) {
    let release = match platform {
        Platform::Linux => &["madvise", "memset"],
        Platform::Darwin => &["coil_darwin_release_pages", "memset"],
        Platform::Windows => {
            for (name, arity, op) in [
                ("system_alloc", 1, "HeapAlloc"),
                ("system_resize", 3, "HeapReAlloc"),
                ("system_free", 2, "HeapFree"),
            ] {
                emit_entry(module, bodies, name, arity, &["GetProcessHeap", op], None);
            }
            for (name, arity, imports) in [
                ("system_map", 1, &["VirtualAlloc"][..]),
                ("system_unmap", 2, &["VirtualFree"]),
                ("system_release", 3, &["VirtualFree", "VirtualAlloc", "memset"]),
                ("system_page_size", 1, &["GetSystemInfo"]),
                ("system_protect", 5, &["VirtualProtect"]),
            ] {
                emit_entry(module, bodies, name, arity, imports, None);
            }
            return;
        }
    };
    // Keep an exact import set per entry, including the original byte
    // hooks' parameter forwarding checks. Page hooks compute their flags.
    for (name, arity, imports, operands) in [
        ("system_alloc", 1, &["malloc"][..], Some(&[0][..])),
        ("system_resize", 3, &["realloc"], Some(&[0, 2])),
        ("system_free", 2, &["free"], Some(&[0])),
        ("system_page_size", 0, &["getpagesize"], None),
        ("system_buffer_class", 2, &[], None),
        ("system_map", 3, &["mmap", "memset"], None),
        ("system_unmap", 2, &["munmap"], None),
        ("system_protect", 4, &["mprotect"], None),
        ("system_release", 3, release, None),
    ] {
        emit_entry(module, bodies, name, arity, imports, operands);
    }
}

fn emit_entry(
    module: &mut ObjectModule,
    bodies: &[native_mir::NativeBody],
    name: &str,
    arity: usize,
    imports: &[&str],
    operands: Option<&[usize]>,
) {
    let f = &bodies
        .iter()
        .find(|b| b.name == name)
        .expect("missing system entry")
        .mir;
    assert_eq!(f.params.len(), arity);
    assert_eq!(f.ret_ty, Some(native_mir::MirTy::I64));
    assert!(f.ret_hi_ty.is_none() && f.ret_more_tys.is_empty());
    assert!(f.params.iter().all(|&v| f.ty(v) == native_mir::MirTy::I64));
    let mut bindings = Vec::new();
    let mut pending = imports.to_vec();
    for block in &f.blocks {
        for inst in &block.insts {
            match inst {
                MirInst::LoadStatic { dest, .. } => bindings.push(*dest),
                MirInst::ExternCall { sig, args, .. } => {
                    // Only the library, descriptor and address prefix
                    // is replaced by the direct linker's relocation.
                    let symbol = sig.symbol.as_str();
                    let index = pending
                        .iter()
                        .position(|&s| s == symbol)
                        .expect("unexpected system import");
                    pending.swap_remove(index);
                    assert_eq!(&args[..3], &bindings[bindings.len() - 3..]);
                    if let Some(indices) = operands {
                        assert!(
                            args[3..]
                                .iter()
                                .copied()
                                .eq(indices.iter().map(|&i| f.params[i]))
                        );
                    }
                    assert!(sig.variadic.is_none() && sig.structs.is_empty());
                    let (params, _) = abi(symbol);
                    assert_eq!(args.len(), 3 + params.len());
                    assert_eq!(sig.params, vec![common::tag::INT; params.len()]);
                    assert_eq!(
                        sig.ret,
                        if matches!(symbol, "free" | "GetSystemInfo") {
                            common::tag::VOID
                        } else {
                            common::tag::INT
                        }
                    );
                }
                // Out-parameters the host supplies are read back in place.
                MirInst::HostInvoke { native_id, .. }
                    if matches!(*native_id, common::MEM_LOAD32_ID | common::NUM_WRAPPING_ADD_ID) => {}
                MirInst::Phi { .. }
                | MirInst::Const { .. }
                | MirInst::Cmp { .. }
                | MirInst::Select { .. }
                | MirInst::Unary { .. }
                | MirInst::Bin { .. } => {}
                _ => panic!("unsupported system instruction {inst:?}"),
            }
        }
    }
    assert!(pending.is_empty());
    assert_eq!(bindings.len(), 3 * imports.len());
    for block in &f.blocks {
        for inst in &block.insts {
            if let MirInst::ExternCall { args, .. } = inst {
                assert!(args[3..].iter().all(|v| !bindings.contains(v)));
            } else {
                assert!(inst.operands().iter().all(|v| !bindings.contains(v)));
            }
        }
        assert!(
            block
                .term
                .as_ref()
                .unwrap()
                .uses()
                .all(|v| !bindings.contains(&v))
        );
    }
    bootstrap_native::emit_linked(module, f, name, imports);
}

use cranelift_codegen::ir::Type;

/// Target C prototypes for the private unit alone. Coil sees only int words.
pub fn abi(symbol: &str) -> (&'static [Type], Option<Type>) {
    use cranelift_codegen::ir::types::{I32, I64};
    match symbol {
        "coil_cleanup_host" => (&[I64, I64, I64], Some(I64)),
        "coil_darwin_release_pages" => (&[I64, I64], Some(I64)),
        "GetProcessHeap" => (&[], Some(I64)),
        "HeapAlloc" => (&[I64, I32, I64], Some(I64)),
        "HeapReAlloc" => (&[I64, I32, I64, I64], Some(I64)),
        "HeapFree" => (&[I64, I32, I64], Some(I32)),
        "VirtualAlloc" => (&[I64, I64, I32, I32], Some(I64)),
        "VirtualFree" => (&[I64, I64, I32], Some(I32)),
        "VirtualProtect" => (&[I64, I64, I32, I64], Some(I32)),
        "GetSystemInfo" => (&[I64], None),
        "getpagesize" => (&[], Some(I32)),
        "malloc" => (&[I64], Some(I64)),
        "realloc" => (&[I64, I64], Some(I64)),
        "free" => (&[I64], None),
        "mmap" => (&[I64, I64, I32, I32, I32, I64], Some(I64)),
        "munmap" => (&[I64, I64], Some(I32)),
        "mprotect" | "madvise" => (&[I64, I64, I32], Some(I32)),
        "memset" => (&[I64, I32, I64], Some(I64)),
        _ => panic!("unknown system import {symbol}"),
    }
}

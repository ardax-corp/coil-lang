//! `common::c_abi` against the C compiler: a generated C program calls an
//! assembly function that records every argument register and the stack
//! with hundreds of signatures (and returns hundreds of results through a
//! probe), and each value must sit where `classify` says it does.
//!
//! The ABI defaults to the host's. To check another one, build the program
//! with that target's compiler and run it under an emulator, for example
//! AArch64 Linux from x86-64:
//!
//! ```text
//! COIL_ABI_TARGET=arm64 COIL_ABI_CC=aarch64-linux-gnu-gcc \
//!   COIL_ABI_RUNNER="qemu-aarch64 -L /usr/aarch64-linux-gnu" \
//!   cargo test -p common --test c_abi_cc
//! ```
//!
//! `COIL_ABI_SEED` picks other signatures. Linux (ELF assembly) on x86-64
//! and AArch64 only.

#![cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]

use common::c_abi::{Abi, ArgPlan, CStruct, CType, CallPlan, Loc, Reg, RetPlan, Scalar, classify};
use std::fmt::Write as _;
use std::process::Command;

const STACK_WINDOW: usize = 2048;
const ARG_CASES: usize = 700;
const RET_CASES: usize = 250;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const SCALARS: [Scalar; 11] = [Scalar::I8, Scalar::U8, Scalar::I16, Scalar::U16, Scalar::I32, Scalar::U32, Scalar::I64, Scalar::U64, Scalar::Ptr, Scalar::F32, Scalar::F64];

fn c_name(s: Scalar) -> &'static str {
    match s {
        Scalar::I8 => "int8_t",
        Scalar::U8 => "uint8_t",
        Scalar::I16 => "int16_t",
        Scalar::U16 => "uint16_t",
        Scalar::I32 => "int32_t",
        Scalar::U32 => "uint32_t",
        Scalar::I64 => "int64_t",
        Scalar::U64 => "uint64_t",
        Scalar::Ptr => "void *",
        Scalar::F32 => "float",
        Scalar::F64 => "double",
    }
}

fn random_struct(rng: &mut Rng) -> CStruct {
    let fields: Vec<Scalar> = match rng.below(4) {
        // A homogeneous float aggregate (or not quite: up to five fields).
        0 => {
            let t = if rng.below(2) == 0 { Scalar::F32 } else { Scalar::F64 };
            (0..1 + rng.below(5)).map(|_| t).collect()
        }
        // Small integers, packing into few bytes.
        1 => (0..1 + rng.below(7)).map(|_| [Scalar::I8, Scalar::U8, Scalar::I16, Scalar::I32][rng.below(4) as usize]).collect(),
        _ => (0..1 + rng.below(6)).map(|_| SCALARS[rng.below(11) as usize]).collect(),
    };
    CStruct::of(&fields)
}

fn random_type(rng: &mut Rng, variadic: bool) -> CType {
    if rng.below(3) == 0 {
        return CType::Struct(random_struct(rng));
    }
    if variadic {
        // As C's default promotions leave them.
        return CType::Scalar([Scalar::I32, Scalar::I64, Scalar::U64, Scalar::Ptr, Scalar::F64][rng.below(5) as usize]);
    }
    CType::Scalar(SCALARS[rng.below(11) as usize])
}

/// A value's C initializer and its bytes (`None`: padding, unknown).
struct Value {
    init: String,
    bytes: Vec<Option<u8>>,
}

fn scalar_value(s: Scalar, seed: u64) -> (String, Vec<u8>) {
    match s {
        Scalar::F32 => {
            let v = (seed % 100_000) as f32 * 0.25 + 1.5;
            (format!("{v:?}f"), v.to_le_bytes().to_vec())
        }
        Scalar::F64 => {
            let v = (seed % 1_000_000) as f64 * 0.125 + 2.5;
            (format!("{v:?}"), v.to_le_bytes().to_vec())
        }
        Scalar::Ptr => (format!("(void *)0x{seed:x}ull"), seed.to_le_bytes().to_vec()),
        _ => {
            let n = s.size() as usize;
            let bytes = seed.to_le_bytes()[..n].to_vec();
            let mut v = 0u64;
            for (i, b) in bytes.iter().enumerate() {
                v |= u64::from(*b) << (8 * i);
            }
            (format!("({})0x{v:x}ull", c_name(s)), bytes)
        }
    }
}

fn value(t: &CType, rng: &mut Rng) -> Value {
    match t {
        CType::Scalar(s) => {
            let (init, bytes) = scalar_value(*s, rng.next());
            Value { init, bytes: bytes.into_iter().map(Some).collect() }
        }
        CType::Struct(st) => {
            let mut bytes = vec![None; st.size as usize];
            let mut inits = Vec::new();
            for &(off, f) in &st.fields {
                let (init, b) = scalar_value(f, rng.next());
                for (i, x) in b.into_iter().enumerate() {
                    bytes[off as usize + i] = Some(x);
                }
                inits.push(init);
            }
            Value { init: format!("{{ {} }}", inits.join(", ")), bytes }
        }
    }
}

fn struct_def(name: &str, st: &CStruct) -> String {
    let mut s = String::from("typedef struct { ");
    for (i, &(_, f)) in st.fields.iter().enumerate() {
        let _ = write!(s, "{} f{i}; ", c_name(f));
    }
    let _ = writeln!(s, "}} {name};");
    for (i, &(off, _)) in st.fields.iter().enumerate() {
        let _ = writeln!(s, "_Static_assert(offsetof({name}, f{i}) == {off}, \"layout\");");
    }
    let _ = writeln!(s, "_Static_assert(sizeof({name}) == {} && _Alignof({name}) == {}, \"layout\");", st.size, st.align);
    s
}

const PRELUDE: &str = r#"
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
__attribute__((visibility("hidden"))) uint64_t g_regs[19];
__attribute__((visibility("hidden"))) unsigned char g_stack[2048];
__attribute__((visibility("hidden"))) uint64_t g_ret[6];
__attribute__((visibility("hidden"))) unsigned char g_sret[64];
void coil_abi_dump(void);
void coil_abi_retprobe(void *fn, void *sret);
static void hex(const unsigned char *p, size_t n) {
    for (size_t i = 0; i < n; i++) printf("%02x", p[i]);
}
static void report_args(int k) {
    printf("A %d ", k);
    hex((const unsigned char *)g_regs, sizeof g_regs);
    printf(" ");
    hex(g_stack, sizeof g_stack);
    printf("\n");
}
static void report_ret(int k) {
    printf("R %d ", k);
    hex((const unsigned char *)g_ret, sizeof g_ret);
    printf(" ");
    hex(g_sret, sizeof g_sret);
    printf("\n");
}
"#;

// g_regs: integer argument registers at 0..9 (x86-64: rdi rsi rdx rcx r8
// r9; AArch64: x0..x8), floating-point ones at 9..17, `rax` (`al`) at 17,
// the stack pointer at entry (the first stack argument) at 18.
const ASM_X86_64: &str = r#"
__asm__(
    ".intel_syntax noprefix\n"
    ".text\n"
    ".globl coil_abi_dump\n"
    "coil_abi_dump:\n"
    "  mov [rip+g_regs+0], rdi\n"
    "  mov [rip+g_regs+8], rsi\n"
    "  mov [rip+g_regs+16], rdx\n"
    "  mov [rip+g_regs+24], rcx\n"
    "  mov [rip+g_regs+32], r8\n"
    "  mov [rip+g_regs+40], r9\n"
    "  movsd [rip+g_regs+72], xmm0\n"
    "  movsd [rip+g_regs+80], xmm1\n"
    "  movsd [rip+g_regs+88], xmm2\n"
    "  movsd [rip+g_regs+96], xmm3\n"
    "  movsd [rip+g_regs+104], xmm4\n"
    "  movsd [rip+g_regs+112], xmm5\n"
    "  movsd [rip+g_regs+120], xmm6\n"
    "  movsd [rip+g_regs+128], xmm7\n"
    "  mov [rip+g_regs+136], rax\n"
    "  lea rsi, [rsp+8]\n"
    "  mov [rip+g_regs+144], rsi\n"
    "  lea rdi, [rip+g_stack]\n"
    "  mov ecx, 256\n"
    "  rep movsq\n"
    "  ret\n"
    ".globl coil_abi_retprobe\n"
    "coil_abi_retprobe:\n"
    "  push rbx\n"
    "  mov r11, rdi\n"
    "  mov rdi, rsi\n"
    "  call r11\n"
    "  mov [rip+g_ret+0], rax\n"
    "  mov [rip+g_ret+8], rdx\n"
    "  movsd [rip+g_ret+16], xmm0\n"
    "  movsd [rip+g_ret+24], xmm1\n"
    "  pop rbx\n"
    "  ret\n"
    ".att_syntax\n"
);
"#;

const ASM_AARCH64: &str = r#"
__asm__(
    ".text\n"
    ".globl coil_abi_dump\n"
    "coil_abi_dump:\n"
    "  adrp x16, g_regs\n"
    "  add x16, x16, :lo12:g_regs\n"
    "  stp x0, x1, [x16]\n"
    "  stp x2, x3, [x16, #16]\n"
    "  stp x4, x5, [x16, #32]\n"
    "  stp x6, x7, [x16, #48]\n"
    "  str x8, [x16, #64]\n"
    "  stp d0, d1, [x16, #72]\n"
    "  stp d2, d3, [x16, #88]\n"
    "  stp d4, d5, [x16, #104]\n"
    "  stp d6, d7, [x16, #120]\n"
    "  mov x9, sp\n"
    "  str x9, [x16, #144]\n"
    "  adrp x10, g_stack\n"
    "  add x10, x10, :lo12:g_stack\n"
    "  mov x11, #256\n"
    "1:\n"
    "  ldr x12, [x9], #8\n"
    "  str x12, [x10], #8\n"
    "  subs x11, x11, #1\n"
    "  b.ne 1b\n"
    "  ret\n"
    ".globl coil_abi_retprobe\n"
    "coil_abi_retprobe:\n"
    "  stp x29, x30, [sp, #-16]!\n"
    "  mov x9, x0\n"
    "  mov x8, x1\n"
    "  blr x9\n"
    "  adrp x16, g_ret\n"
    "  add x16, x16, :lo12:g_ret\n"
    "  stp x0, x1, [x16]\n"
    "  stp d0, d1, [x16, #16]\n"
    "  stp d2, d3, [x16, #32]\n"
    "  ldp x29, x30, [sp], #16\n"
    "  ret\n"
);
"#;

struct ArgCase {
    params: Vec<CType>,
    variadic: Option<Vec<CType>>,
    values: Vec<Value>,
}

struct RetCase {
    ret: CType,
    value: Value,
}

fn c_type(t: &CType, name: &str) -> String {
    match t {
        CType::Scalar(s) => c_name(*s).to_string(),
        CType::Struct(_) => name.to_string(),
    }
}

fn program(abi: Abi, args: &[ArgCase], rets: &[RetCase]) -> String {
    let mut c = String::from(PRELUDE);
    c.push_str(match abi {
        Abi::SysV64 => ASM_X86_64,
        Abi::Arm64 => ASM_AARCH64,
        _ => panic!("no probe for {abi:?}"),
    });
    for (k, case) in args.iter().enumerate() {
        let all: Vec<&CType> = case.params.iter().chain(case.variadic.iter().flatten()).collect();
        let mut tys = Vec::new();
        for (i, t) in all.iter().enumerate() {
            let name = format!("A{k}_{i}");
            if let CType::Struct(st) = t {
                c.push_str(&struct_def(&name, st));
            }
            tys.push(c_type(t, &name));
        }
        let mut proto: Vec<String> = tys[..case.params.len()].to_vec();
        if case.variadic.is_some() {
            proto.push("...".into());
        }
        if proto.is_empty() {
            proto.push("void".into());
        }
        let _ = writeln!(c, "__attribute__((noinline)) static void case_{k}(void) {{");
        for (i, (ty, v)) in tys.iter().zip(&case.values).enumerate() {
            let _ = writeln!(c, "    {ty} a{i} = {};", v.init);
        }
        let names: Vec<String> = (0..tys.len()).map(|i| format!("a{i}")).collect();
        let _ = writeln!(c, "    ((void (*)({}))coil_abi_dump)({});", proto.join(", "), names.join(", "));
        let _ = writeln!(c, "}}");
    }
    for (k, case) in rets.iter().enumerate() {
        let name = format!("R{k}");
        if let CType::Struct(st) = &case.ret {
            c.push_str(&struct_def(&name, st));
        }
        let ty = c_type(&case.ret, &name);
        let _ = writeln!(c, "__attribute__((noinline)) static {ty} ret_{k}(void) {{ {ty} r = {}; return r; }}", case.value.init);
    }
    c.push_str("int main(void) {\n");
    for k in 0..args.len() {
        let _ = writeln!(c, "    case_{k}(); report_args({k});");
    }
    for k in 0..rets.len() {
        let _ = writeln!(c, "    memset(g_sret, 0, sizeof g_sret); memset(g_ret, 0, sizeof g_ret); coil_abi_retprobe((void *)ret_{k}, g_sret); report_ret({k});");
    }
    c.push_str("    return 0;\n}\n");
    c
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()).collect()
}

fn reg_word(regs: &[u8], r: Reg) -> &[u8] {
    let i = match r {
        Reg::Gpr(n) => n as usize,
        Reg::Fpr(n) => 9 + n as usize,
    };
    &regs[8 * i..8 * i + 8]
}

fn matches(actual: &[u8], expected: &[Option<u8>]) -> bool {
    actual.len() >= expected.len() && expected.iter().zip(actual).all(|(e, a)| e.is_none_or(|e| e == *a))
}

fn check_args(abi: Abi, k: usize, case: &ArgCase, plan: &CallPlan, regs: &[u8], stack: &[u8], errors: &mut Vec<String>) {
    let sp = u64::from_le_bytes(regs[144..152].try_into().unwrap());
    for (i, (arg, v)) in plan.args.iter().zip(&case.values).enumerate() {
        let ok = match arg {
            ArgPlan::Direct(pieces) => pieces.iter().all(|p| {
                let want = &v.bytes[p.src as usize..(p.src + p.size) as usize];
                let got = match p.loc {
                    Loc::Reg(r) => reg_word(regs, r),
                    Loc::Stack(off) => &stack[off as usize..],
                };
                matches(got, want)
            }),
            ArgPlan::Indirect { loc } => {
                let ptr = match *loc {
                    Loc::Reg(r) => u64::from_le_bytes(reg_word(regs, r).try_into().unwrap()),
                    Loc::Stack(off) => u64::from_le_bytes(stack[off as usize..off as usize + 8].try_into().unwrap()),
                };
                ptr.checked_sub(sp).is_some_and(|off| (off as usize) + v.bytes.len() <= STACK_WINDOW && matches(&stack[off as usize..], &v.bytes))
            }
        };
        if !ok {
            let all: Vec<&CType> = case.params.iter().chain(case.variadic.iter().flatten()).collect();
            errors.push(format!("{abi:?} case {k} arg {i} ({:?}) of {:?}{}: plan {arg:?}", all[i], case.params, case.variadic.as_ref().map_or(String::new(), |v| format!(" ... {v:?}"))));
        }
    }
    if abi == Abi::SysV64 && case.variadic.is_some() && regs[136] != plan.fprs_used {
        errors.push(format!("{abi:?} case {k}: al {} but the plan uses {} vector registers", regs[136], plan.fprs_used));
    }
}

fn check_ret(abi: Abi, k: usize, case: &RetCase, plan: &CallPlan, ret: &[u8], sret: &[u8], errors: &mut Vec<String>) {
    let ok = match &plan.ret {
        RetPlan::Void => true,
        RetPlan::Direct(pieces) => pieces.iter().all(|p| {
            let i = match p.loc {
                Loc::Reg(Reg::Gpr(n)) => n as usize,
                Loc::Reg(Reg::Fpr(n)) => 2 + n as usize,
                Loc::Stack(_) => return false,
            };
            matches(&ret[8 * i..8 * i + 8], &case.value.bytes[p.src as usize..(p.src + p.size) as usize])
        }),
        RetPlan::Indirect { .. } => matches(sret, &case.value.bytes),
    };
    if !ok {
        errors.push(format!("{abi:?} result {k} ({:?}): plan {:?}", case.ret, plan.ret));
    }
}

#[test]
fn classify_agrees_with_the_c_compiler() {
    let abi = match std::env::var("COIL_ABI_TARGET").as_deref() {
        Ok("sysv64") => Abi::SysV64,
        Ok("arm64") => Abi::Arm64,
        Ok(other) => panic!("COIL_ABI_TARGET {other}: sysv64 or arm64"),
        Err(_) => Abi::host().expect("a host ABI"),
    };
    let cc = std::env::var("COIL_ABI_CC").unwrap_or_else(|_| "cc".into());
    let seed = std::env::var("COIL_ABI_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(0x00C0_11AB_1D00_5EED);
    let mut rng = Rng(seed);
    let mut args = Vec::with_capacity(ARG_CASES);
    for _ in 0..ARG_CASES {
        let variadic = rng.below(5) == 0;
        let n = if variadic { 1 + rng.below(3) } else { rng.below(14) };
        let params: Vec<CType> = (0..n).map(|_| random_type(&mut rng, false)).collect();
        let tail = variadic.then(|| (0..1 + rng.below(10)).map(|_| random_type(&mut rng, true)).collect::<Vec<_>>());
        let values = params.iter().chain(tail.iter().flatten()).map(|t| value(t, &mut rng)).collect();
        args.push(ArgCase { params, variadic: tail, values });
    }
    let mut rets = Vec::with_capacity(RET_CASES);
    for _ in 0..RET_CASES {
        let ret = random_type(&mut rng, false);
        let value = value(&ret, &mut rng);
        rets.push(RetCase { ret, value });
    }
    let dir = std::env::temp_dir().join(format!("coil-c-abi-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("abi.c");
    let exe = dir.join("abi");
    std::fs::write(&src, program(abi, &args, &rets)).unwrap();
    let built = match Command::new(&cc).args(["-O1", "-w", "-o"]).arg(&exe).arg(&src).status() {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipped: no C compiler `{cc}`");
            return;
        }
        Err(e) => panic!("{cc}: {e}"),
    };
    assert!(built.success(), "{cc} failed on {}", src.display());
    let mut run = match std::env::var("COIL_ABI_RUNNER") {
        Ok(r) => {
            let mut words = r.split_whitespace();
            let mut cmd = Command::new(words.next().expect("a runner"));
            cmd.args(words);
            cmd.arg(&exe);
            cmd
        }
        Err(_) => Command::new(&exe),
    };
    let out = run.output().unwrap();
    assert!(out.status.success(), "the probe program failed: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8(out.stdout).unwrap();
    let mut errors = Vec::new();
    let (mut seen_args, mut seen_rets) = (0, 0);
    for line in stdout.lines() {
        let mut f = line.split(' ');
        let (kind, k, a, b) = (f.next().unwrap(), f.next().unwrap().parse::<usize>().unwrap(), unhex(f.next().unwrap()), unhex(f.next().unwrap()));
        if kind == "A" {
            let case = &args[k];
            let plan = classify(abi, &case.params, case.variadic.as_deref(), None).unwrap();
            check_args(abi, k, case, &plan, &a, &b, &mut errors);
            seen_args += 1;
        } else {
            let case = &rets[k];
            let plan = classify(abi, &[], None, Some(&case.ret)).unwrap();
            check_ret(abi, k, case, &plan, &a, &b, &mut errors);
            seen_rets += 1;
        }
    }
    assert_eq!((seen_args, seen_rets), (ARG_CASES, RET_CASES), "every case reported");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(errors.is_empty(), "{} disagreements with {cc}:\n{}", errors.len(), errors.iter().take(40).cloned().collect::<Vec<_>>().join("\n"));
}

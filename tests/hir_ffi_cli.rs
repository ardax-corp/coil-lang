//! `extern` calls: the HIR lowering
//! emits them and they run at every opt level and on the wasm engine.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// Compiles `src` with no HIR refusal, then runs it in each mode.
fn check(bin: &str, tmp: &Path, src: &Path) {
    let why = Command::new(bin)
        .args([
            "compile",
            "--allow-dload",
            "sum",
            "--ffi-search-path",
        ])
        .arg(tmp)
        .arg(src)
        .arg("-o")
        .arg(tmp.join("main.ccoil"))
        .output()
        .expect("coil compile");
    let why_err = String::from_utf8_lossy(&why.stderr);
    assert!(why.status.success(), "compile failed: {why_err}");

    // Every body lowers HIR -> MIR directly: none keeps the HIR stack
    // lowering (`hir:` names the refusal otherwise).
    let stats = Command::new(bin)
        .args(["compile", "--opt-stats", "--allow-dload", "sum", "--ffi-search-path"])
        .arg(tmp)
        .arg(src)
        .arg("-o")
        .arg(tmp.join("main.ccoil"))
        .output()
        .expect("coil compile --opt-stats");
    let stats_out = String::from_utf8_lossy(&stats.stdout).into_owned() + &String::from_utf8_lossy(&stats.stderr);
    assert!(stats.status.success(), "compile failed: {stats_out}");
    let refused: Vec<&str> = stats_out
        .lines()
        .filter(|l| l.starts_with("    ") && l.contains("; hir: ") && !l.contains("; hir: lowered)"))
        .collect();
    assert!(refused.is_empty(), "FFI bodies refused direct MIR: {refused:#?}");

    for mode in [&[][..], &["-O", "0"][..], &["--engine", "wasm"][..]] {
        let run = Command::new(bin)
            .args(mode)
            .args(["--allow-dload", "sum", "--dload-trusted", "sum", "--ffi-search-path"])
            .arg(tmp)
            .arg(src)
            .output()
            .expect("coil run");
        assert!(
            run.status.success(),
            "{mode:?} failed: {}",
            String::from_utf8_lossy(&run.stderr)
        );
    }
    let run = run_coil_runtime(bin, tmp, src, "sum");
    assert!(run.status.success(), "the package failed: {}", String::from_utf8_lossy(&run.stderr));
}

/// `src` packaged on the runtime written in Coil, with the C library of
/// `examples/` it calls linked in, and run.
fn run_coil_runtime(bin: &str, tmp: &Path, src: &Path, library: &str) -> std::process::Output {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Command::new("true").output().unwrap();
    }
    let source = match library {
        "fthread" => "foreign_thread.c",
        _ => "sum.c",
    };
    let (object, archive, app) = (tmp.join("lib.o"), tmp.join(format!("lib{library}.a")), tmp.join("app"));
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples").join(source);
    assert!(Command::new("cc").args(["-O2", "-c"]).arg(source).arg("-o").arg(&object).status().expect("cc").success());
    assert!(Command::new("ar").arg("rcs").arg(&archive).arg(&object).status().expect("ar").success());
    let out = Command::new(bin)
        .arg("package")
        .arg(src)
        .args(["--allow-dload", library, "--link-static"])
        .arg(&archive)
        .arg("-o")
        .arg(&app)
        .output()
        .expect("coil package");
    assert!(out.status.success(), "coil package: {}", String::from_utf8_lossy(&out.stderr));
    Command::new(&app).output().expect("the packaged program")
}

#[test]
fn hir_lowers_and_runs_ffi_calls() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tmp = std::env::temp_dir().join(format!("coil_hir_ffi_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let so = tmp.join(coil_cli::libraries::platform_shared_lib_filename("sum"));
    let mut cc = Command::new("cc");
    #[cfg(target_os = "macos")]
    {
        cc.arg("-dynamiclib");
    }
    #[cfg(not(target_os = "macos"))]
    {
        cc.arg("-shared").arg("-fPIC");
    }
    let status = cc
        .args([
            "-O2",
            "-o",
            so.to_str().unwrap(),
            manifest_dir.join("examples/sum.c").to_str().unwrap(),
        ])
        .status()
        .expect("cc");
    assert!(status.success(), "failed to build {}", so.display());

    // Nested calls put the library and function statics under other
    // operands; a `ptr` result moves through a local and a parameter.
    let src = tmp.join("main.coil");
    std::fs::write(
        &src,
        r#"
extern "sum" {
    fn sum(int a, int b) -> int;
    fn get_doubler() -> ptr;
}

fn keep(ptr p) -> ptr {
    return p;
}

fn main() {
    let p = keep(get_doubler());
    let q = p;
    if sum(sum(1, 2), sum(19, 20)) != 42 {
        panic "sum failed";
    }
    let n = 1 + sum(40, 1);
    if n != 42 {
        panic "nested sum failed";
    }
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &src);

    // A spawned thread calls through the library its parent loaded (#2902).
    let threads = tmp.join("threads.coil");
    std::fs::write(
        &threads,
        r#"
use thread::{join, spawn};

extern "sum" {
    fn sum(int a, int b) -> int;
}

fn work() -> int {
    return sum(40, 2);
}

fn main() {
    let t = match spawn(fn () => work()) {
        Result::Ok(t) => t,
        Result::Err(_) => panic "spawn failed",
    };
    let r = match join(t) {
        Result::Ok(v) => v,
        Result::Err(_) => panic "the thread's extern call failed",
    };
    if r + sum(0, 0) != 42 {
        panic "wrong sum";
    }
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &threads);

    // A `Vec<T>` extern param is a pointer to the elements; a fixed
    // `[T; N]` passes the same way, as `[T]` params took it (#890).
    let arrays = tmp.join("arrays.coil");
    std::fs::write(
        &arrays,
        r#"
extern "sum" {
    fn sum_array(Vec<int> arr, int n) -> int;
}

fn main() {
    let v: Vec<int> = [1, 2, 3];
    if sum_array(v, 3) != 6 {
        panic "Vec argument failed";
    }
    let fixed: [int; 3] = [10, 20, 12];
    if sum_array(fixed, 3) != 42 {
        panic "fixed array argument failed";
    }
    if sum_array([4, 5], 2) != 9 {
        panic "literal argument failed";
    }
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &arrays);

    // A `Vec<float32>` extern param is a C `float *`: its singles are lent
    // in place, or copied in and written back, and C's writes show up in
    // the `Vec` either way.
    let floats = tmp.join("floats32.coil");
    std::fs::write(
        &floats,
        r#"
extern "sum" {
    fn scale_floats(Vec<float32> xs, int n, float32 k);
    fn sum_floats(Vec<float32> xs, int n) -> float;
}

fn main() {
    let v: Vec<float32> = [0.5, 1.5, -2.0];
    scale_floats(v, 3, 2.0);
    if v[0] != 1.0 || v[1] != 3.0 || v[2] != -4.0 {
        panic "Vec<float32> was not written in place";
    }
    if sum_floats(v, 3) != 0.0 {
        panic "Vec<float32> sum failed";
    }
    let w: Vec<float32> = Vec::new();
    w.push(0.1);
    w.push(0.2);
    scale_floats(w, 2, 10.0);
    if w[0] != (1.0 as float32) || w[1] != (2.0 as float32) {
        panic "pushed Vec<float32> was not written";
    }
    if sum_floats([1.0, 2.5], 2) != 3.5 {
        panic "literal Vec<float32> argument failed";
    }
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &floats);

    // `ConstBytes` lends a string's bytes in place and copies a `Vec<byte>`
    // without writing it back. The argument string is a temporary, so only
    // the runtime's in-flight argument roots keep it alive while the callback
    // allocates enough to collect.
    let const_bytes = tmp.join("const_bytes.coil");
    std::fs::write(
        &const_bytes,
        r#"
use ffi::types::{ConstBytes};
use string::{format, to_bytes};

extern "sum" {
    fn sum_bytes(ConstBytes data, int n) -> int;
    fn sum_bytes_after_cb(ConstBytes data, int n, fn(int n) -> int cb) -> int;
}

fn churn(int n) -> int {
    let i = 0;
    let keep = "";
    while i < 20000 {
        keep = format("%i-%i", i, n);
        i = i + 1;
    }
    return keep.len();
}

fn main() {
    let s = format("%s%s", "AB", "C");
    if sum_bytes(s, 3) != 65 + 66 + 67 {
        panic "string view failed";
    }
    let v: Vec<byte> = to_bytes("ab");
    let m = sum_bytes(v, 2);
    if m != 97 + 98 || v[0] != (97 as byte) {
        panic "Vec<byte> view failed";
    }
    let k = sum_bytes_after_cb(format("%s%s", "xy", "z"), 3, churn);
    if k != 120 + 121 + 122 {
        panic "view did not survive the callback";
    }
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &const_bytes);

    // A module `const` set at startup or a `static let` as an `extern`
    // argument is a value, not a callback (#868).
    let globals = tmp.join("globals.coil");
    std::fs::write(
        &globals,
        r#"
extern "sum" {
    fn sum(int a, int b) -> int;
}

fn forty() -> int {
    return 40;
}

const FORTY = forty();
static let two: int = 2;

fn main() {
    if sum(FORTY, two) != 42 {
        panic "global arguments failed";
    }
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &globals);

    // A class's `ptr` field is a one-word scalar slot: `new` stores it, a
    // method and `drop` read it, and an assignment replaces it (#1507).
    let ptr_field = tmp.join("ptr_field.coil");
    std::fs::write(
        &ptr_field,
        r#"
extern "sum" {
    fn get_doubler() -> ptr;
    fn apply_cb(ptr cb, int x) -> int;
}

class H {
    pub handle: ptr,
    live: bool,
}

impl H {
    pub fn run(int x) -> int {
        if self.live {
            return apply_cb(self.handle, x);
        }
        return 0;
    }

    fn drop() {
        if self.live {
            if apply_cb(self.handle, 4) != 8 {
                panic "drop read a bad handle";
            }
            self.live = false;
        }
    }
}

fn main() {
    let h = new H(get_doubler(), true);
    if h.run(21) != 42 {
        panic "ptr field read failed";
    }
    h.handle = get_doubler();
    let p = h.handle;
    if apply_cb(p, 5) != 10 || h.run(6) != 12 {
        panic "ptr field write failed";
    }
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &ptr_field);

    // A void `extern` call leaves the operand stack as it found it: more
    // calls than the stack has slots, in `main`'s loop and in a callee the
    // loop calls, a `(ptr, int, int)` shape and a no-argument one (#1638).
    let void_calls = tmp.join("void_calls.coil");
    std::fs::write(
        &void_calls,
        r#"
extern "sum" {
    fn get_doubler() -> ptr;
    fn sum_note(ptr tag, int a, int b);
    fn sum_reset();
    fn sum_noted() -> int;
}

fn note(ptr p, int i) {
    sum_reset();
    sum_note(p, i, 1);
}

fn main() {
    let p = get_doubler();
    let n = 1100000;
    let i = 0;
    while i < n {
        sum_note(p, 1, 0);
        i = i + 1;
    }
    if sum_noted() != n {
        panic "void calls in main lost a call";
    }
    let j = 0;
    while j < n {
        note(p, j);
        j = j + 1;
    }
    if sum_noted() != n {
        panic "void calls in a callee lost a call";
    }
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &void_calls);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// An `extern` takes `Bytes` / `ConstBytes` parameters (#1665): `ConstBytes` reads a `string` or a `Vec<byte>`,
/// `Bytes` writes into a `Vec<byte>` (also when the same array is passed
/// twice), and a `readonly` buffer goes only to `ConstBytes`.
#[test]
fn extern_byte_buffer_params() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tmp = std::env::temp_dir().join(format!("coil_extern_bytes_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let so = tmp.join(coil_cli::libraries::platform_shared_lib_filename("sum"));
    let mut cc = Command::new("cc");
    #[cfg(target_os = "macos")]
    {
        cc.arg("-dynamiclib");
    }
    #[cfg(not(target_os = "macos"))]
    {
        cc.arg("-shared").arg("-fPIC");
    }
    let status = cc
        .args([
            "-O2",
            "-o",
            so.to_str().unwrap(),
            manifest_dir.join("examples/sum.c").to_str().unwrap(),
        ])
        .status()
        .expect("cc");
    assert!(status.success(), "failed to build {}", so.display());

    let src = tmp.join("bytes.coil");
    std::fs::write(
        &src,
        r#"
use ffi::types::{Bytes, ConstBytes, Float32Buf};
use string::{format, to_bytes};

extern "sum" {
    fn sum_bytes(ConstBytes buf, int n) -> int;
    fn copy_bytes(Bytes dst, ConstBytes src, int n);
    fn fill_bytes(bytes buf, int n, int v);
    fn scale_ints(Vec<int> xs, int n, int k);
    fn sum_array(Vec<int> xs, int n) -> int;
    fn scale_doubles(Vec<float> xs, int n, float k);
    fn scale_floats(Bytes xs, int n, float32 k);
    fn sum_floats(ConstBytes xs, int n) -> float;
}

fn main() {
    if sum_bytes(format("%s%s", "AB", "C"), 3) != 65 + 66 + 67 {
        panic "string view failed";
    }
    let v: Vec<byte> = to_bytes("ab");
    if sum_bytes(v, 2) != 97 + 98 || v[0] != (97 as byte) {
        panic "Vec<byte> view failed";
    }
    fill_bytes(v, 2, 120);
    if v[0] != (120 as byte) || v[1] != (120 as byte) {
        panic "Bytes write failed";
    }
    let d: Vec<byte> = to_bytes("..");
    copy_bytes(d, "yz", 2);
    if d[0] != (121 as byte) || d[1] != (122 as byte) {
        panic "Bytes copy failed";
    }
    copy_bytes(d, d, 2);
    if d[0] != (121 as byte) || d[1] != (122 as byte) {
        panic "same-array copy failed";
    }
    let xs = [1, 2, 3];
    scale_ints(xs, 3, 10);
    if xs[0] != 10 || xs[2] != 30 || sum_array(xs, 3) != 60 {
        panic "Vec<int> write-back failed";
    }
    // A number array is lent in place: the callee's writes are the array's,
    // and a copy made before the call keeps its values.
    let fs = [1.5, 2.5];
    let before = fs;
    scale_doubles(fs, 2, 2.0);
    if fs[0] != 3.0 || fs[1] != 5.0 || before[0] != 1.5 {
        panic "Vec<float> write failed";
    }
    let big = Vec::new();
    let i = 0;
    while i < 1000 {
        big.push(0);
        i = i + 1;
    }
    big[999] = 7;
    scale_ints(big, 1000, 3);
    if big[999] != 21 || sum_array(big, 1000) != 21 {
        panic "large Vec<int> write failed";
    }
    // A Float32Buf is a C `float *` through a byte parameter.
    let f = Float32Buf::from([1.5, -2.0, 0.25]);
    scale_floats(f.bytes(), f.len(), 4.0);
    if f.get(0) != 6.0 || f.get(1) != -8.0 || f.get(2) != 1.0 || sum_floats(f.bytes(), 3) != -1.0 {
        panic "Float32Buf as float* failed";
    }
    // A function returning an `Option` / `Result` around an extern's int
    // result: the int cannot hold the buffer, so the caller does not share
    // it and the `Bytes` write reaches it.
    let w: Vec<byte> = to_bytes("..");
    if fill_and_sum(w) != Some(2 * 119) || w[0] != (119 as byte) {
        panic "Bytes write behind an Option result failed";
    }
    if fill_checked(w) != Ok(2 * 118) || w[1] != (118 as byte) {
        panic "Bytes write behind a Result result failed";
    }
}

fn fill_and_sum(Vec<byte> buf) -> Option<int> {
    fill_bytes(buf, 2, 119);
    return Some(sum_bytes(buf, 2));
}

fn fill_checked(Vec<byte> buf) -> Result<int, string> {
    fill_bytes(buf, 2, 118);
    let n = sum_bytes(buf, 2);
    if n < 0 {
        return Err("negative");
    }
    return Ok(n);
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &src);

    // A string with a NUL byte cannot be a C string: the call panics, with
    // the same message in every mode.
    let nul = tmp.join("nul.coil");
    std::fs::write(
        &nul,
        r#"
extern "sum" {
    fn str_len(string s) -> int;
}

fn main() {
    let s = "a" + "\0" + "b";
    let _ = str_len(s);
}
"#,
    )
    .unwrap();
    for mode in [&[][..], &["-O", "0"][..], &["--engine", "wasm"][..]] {
        let run = Command::new(&bin)
            .args(mode)
            .args(["--allow-dload", "sum", "--dload-trusted", "sum", "--ffi-search-path"])
            .arg(&tmp)
            .arg(&nul)
            .output()
            .expect("coil run");
        let err = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success() && err.contains("NUL"), "{mode:?}: a string with a NUL byte passed: {err}");
    }

    let ro = tmp.join("readonly.coil");
    std::fs::write(
        &ro,
        r#"
use ffi::types::Bytes;
use string::to_bytes;

extern "sum" {
    fn fill_bytes(Bytes buf, int n, int v);
}

fn main() {
    let v: readonly Vec<byte> = to_bytes("ab");
    fill_bytes(v, 2, 120);
}
"#,
    )
    .unwrap();
    let out = Command::new(&bin)
        .args(["compile", "--allow-dload", "sum", "--ffi-search-path"])
        .arg(&tmp)
        .arg(&ro)
        .arg("-o")
        .arg(tmp.join("ro.ccoil"))
        .output()
        .expect("coil compile");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("E0107"), "readonly Bytes argument compiled: {err}");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// An `#[owned]` extern's string result is copied, then freed: with the
/// library's own function (`#[owned(free = "sum_free")]`, which counts
/// its calls) or with `free`. A null result frees nothing.
#[test]
fn extern_owned_string_results() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tmp = std::env::temp_dir().join(format!("coil_extern_owned_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let so = tmp.join(coil_cli::libraries::platform_shared_lib_filename("sum"));
    let mut cc = Command::new("cc");
    #[cfg(target_os = "macos")]
    {
        cc.arg("-dynamiclib");
    }
    #[cfg(not(target_os = "macos"))]
    {
        cc.arg("-shared").arg("-fPIC");
    }
    let status = cc
        .args([
            "-O2",
            "-o",
            so.to_str().unwrap(),
            manifest_dir.join("examples/sum.c").to_str().unwrap(),
        ])
        .status()
        .expect("cc");
    assert!(status.success(), "failed to build {}", so.display());

    let src = tmp.join("owned.coil");
    std::fs::write(
        &src,
        r##"
extern "sum" {
    #[owned(free = "sum_free")]
    fn owned_greeting(string name) -> string;
    #[owned]
    fn owned_plain(string name) -> string;
    fn sum_free(ptr p);
    fn sum_free_count() -> int;
}

fn main() {
    let i = 0;
    while i < 1000 {
        if owned_greeting("coil") != "hello, coil" {
            panic "owned string copy failed";
        }
        i = i + 1;
    }
    if sum_free_count() != 1000 {
        panic "owned string not freed with sum_free";
    }
    if owned_plain("x") != "plain x" || sum_free_count() != 1000 {
        panic "#[owned] with free failed";
    }
}
"##,
    )
    .unwrap();
    check(&bin, &tmp, &src);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// `#[symbol("C_name")]` binds a second Coil declaration to a C function
/// another one already names, with a signature of its own.
#[test]
fn extern_symbol_attribute_binds_one_c_function_twice() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tmp = std::env::temp_dir().join(format!("coil_extern_symbol_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let so = tmp.join(coil_cli::libraries::platform_shared_lib_filename("sum"));
    let mut cc = Command::new("cc");
    #[cfg(target_os = "macos")]
    {
        cc.arg("-dynamiclib");
    }
    #[cfg(not(target_os = "macos"))]
    {
        cc.arg("-shared").arg("-fPIC");
    }
    let status = cc
        .args([
            "-O2",
            "-o",
            so.to_str().unwrap(),
            manifest_dir.join("examples/sum.c").to_str().unwrap(),
        ])
        .status()
        .expect("cc");
    assert!(status.success(), "failed to build {}", so.display());

    let src = tmp.join("symbol.coil");
    std::fs::write(
        &src,
        r##"
extern "sum" {
    fn sum_array(Vec<int> xs, int n) -> int;
    #[symbol("sum_array")]
    fn sum_prefix(Vec<int> xs, int n) -> int;
    #[symbol("sum")]
    fn add(int a, int b) -> int;
}

fn main() {
    let xs = [1, 2, 3, 4, 5];
    if sum_array(xs, 5) != 15 || sum_prefix(xs, 2) != 3 || add(40, 2) != 42 {
        panic "#[symbol] did not bind the C function";
    }
}
"##,
    )
    .unwrap();
    check(&bin, &tmp, &src);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A top-level function passed as a C callback from a module other than
/// the main file: the call site finds it by its full name (#3176).
#[test]
fn extern_callback_named_in_a_module() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tmp = std::env::temp_dir().join(format!("coil_callback_module_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("lib/cbmod")).unwrap();

    let so = tmp.join(coil_cli::libraries::platform_shared_lib_filename("sum"));
    let mut cc = Command::new("cc");
    #[cfg(target_os = "macos")]
    {
        cc.arg("-dynamiclib");
    }
    #[cfg(not(target_os = "macos"))]
    {
        cc.arg("-shared").arg("-fPIC");
    }
    let status = cc
        .args([
            "-O2",
            "-o",
            so.to_str().unwrap(),
            manifest_dir.join("examples/sum.c").to_str().unwrap(),
        ])
        .status()
        .expect("cc");
    assert!(status.success(), "failed to build {}", so.display());

    std::fs::write(
        tmp.join("lib/cbmod/twice.coil"),
        r#"
extern "sum" {
    fn apply_cb(fn(int x) -> int cb, int x) -> int;
}

fn double(int x) -> int {
    return x * 2;
}

fn run(int x) -> int {
    return apply_cb(double, x);
}
"#,
    )
    .unwrap();
    let src = tmp.join("main.coil");
    std::fs::write(
        &src,
        r#"
use cbmod::twice::run;

fn main() {
    if run(21) != 42 {
        panic "callback through a module failed";
    }
}
"#,
    )
    .unwrap();
    let out = Command::new(&bin)
        .arg("--root")
        .arg(tmp.join("lib"))
        .args(["--allow-dload", "sum", "--dload-trusted", "sum", "--ffi-search-path"])
        .arg(&tmp)
        .arg(&src)
        .output()
        .expect("coil");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "a callback named in a module: {err}");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A program whose C code calls back passes buffers and structs too: a
/// `Bytes` buffer C fills after a callback that makes extern calls with
/// buffers of its own, a C `double *` array, and a struct too large for
/// registers as an argument and a result (#3021).
#[test]
fn callback_program_buffers_and_structs() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tmp = std::env::temp_dir().join(format!("coil_cb_buffers_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let so = tmp.join(coil_cli::libraries::platform_shared_lib_filename("sum"));
    let mut cc = Command::new("cc");
    #[cfg(target_os = "macos")]
    {
        cc.arg("-dynamiclib");
    }
    #[cfg(not(target_os = "macos"))]
    {
        cc.arg("-shared").arg("-fPIC");
    }
    let status = cc
        .args([
            "-O2",
            "-o",
            so.to_str().unwrap(),
            manifest_dir.join("examples/sum.c").to_str().unwrap(),
        ])
        .status()
        .expect("cc");
    assert!(status.success(), "failed to build {}", so.display());

    let src = tmp.join("cb_buffers.coil");
    std::fs::write(
        &src,
        r#"
use ffi::types::{Bytes, ConstBytes};
use string::{to_bytes};

extern struct Triple {
    a: int,
    b: int,
    c: int,
};

extern "sum" {
    fn fill_after_cb(Bytes buf, int n, int v, fn(int n) -> int cb) -> int;
    fn fill_bytes(Bytes buf, int n, int v);
    fn sum_bytes(ConstBytes buf, int n) -> int;
    fn scale_doubles(Vec<float> xs, int n, float k);
    fn triple_rot(Triple t) -> Triple;
    fn triple_sum(int k, Triple t) -> int;
}

fn inner(int n) -> int {
    let w: Vec<byte> = to_bytes("..");
    fill_bytes(w, 2, 65);
    let t = triple_rot({ a: n, b: 2, c: 3 });
    return sum_bytes(w, 2) + t.c;
}

fn main() {
    let v: Vec<byte> = to_bytes("abc");
    let r = fill_after_cb(v, 3, 120, inner);
    if r != 65 + 65 + 3 {
        panic "callback's own buffers failed";
    }
    if v[0] != (120 as byte) || v[2] != (120 as byte) {
        panic "Bytes write around a callback failed";
    }
    let fs = [1.5, 2.5];
    scale_doubles(fs, 2, 2.0);
    if fs[0] != 3.0 || fs[1] != 5.0 {
        panic "Vec<float> in a callback program failed";
    }
    let t = triple_rot({ a: 1, b: 2, c: 3 });
    if t.a != 2 || t.b != 3 || t.c != 1 || triple_sum(2, t) != 12 {
        panic "large struct in a callback program failed";
    }
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &src);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A C callback takes up to eight parameters, and C `float`s (#3024)
/// (`float32`) as parameters and its result.
#[test]
fn callback_eight_params_and_float32() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tmp = std::env::temp_dir().join(format!("coil_cb_eight_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let so = tmp.join(coil_cli::libraries::platform_shared_lib_filename("sum"));
    let mut cc = Command::new("cc");
    #[cfg(target_os = "macos")]
    {
        cc.arg("-dynamiclib");
    }
    #[cfg(not(target_os = "macos"))]
    {
        cc.arg("-shared").arg("-fPIC");
    }
    let status = cc
        .args([
            "-O2",
            "-o",
            so.to_str().unwrap(),
            manifest_dir.join("examples/sum.c").to_str().unwrap(),
        ])
        .status()
        .expect("cc");
    assert!(status.success(), "failed to build {}", so.display());

    let src = tmp.join("cb_eight.coil");
    std::fs::write(
        &src,
        r#"
extern "sum" {
    fn apply_cb8(fn(int a, float b, float32 c, int d, bool e, int f, int g, int h) -> float cb) -> float;
    fn apply_f32_cb(fn(float32 a, float32 b) -> float32 cb, float32 a, float32 b) -> float32;
}

fn eight(int a, float b, float32 c, int d, bool e, int f, int g, int h) -> float {
    let k = if e {
        100
    } else {
        0
    };
    return (a + d + f + g + h + k) as float + b + c as float;
}

fn mul(float32 a, float32 b) -> float32 {
    return a * b;
}

fn main() {
    if apply_cb8(eight) != 125.0 {
        panic "eight-parameter callback failed";
    }
    if apply_f32_cb(mul, 1.5, 0.25) != 0.375 {
        panic "float32 callback failed";
    }
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &src);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A closure is a C callback where the C signature has a `void *`
/// userdata (`userdata`): the extern call passes the closure there, and C
/// passes it back on each call, also on a later call when C keeps it.
#[test]
fn closure_callbacks_through_userdata() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tmp = std::env::temp_dir().join(format!("coil_cb_userdata_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let so = tmp.join(coil_cli::libraries::platform_shared_lib_filename("sum"));
    let mut cc = Command::new("cc");
    #[cfg(target_os = "macos")]
    {
        cc.arg("-dynamiclib");
    }
    #[cfg(not(target_os = "macos"))]
    {
        cc.arg("-shared").arg("-fPIC");
    }
    let status = cc
        .args([
            "-O2",
            "-o",
            so.to_str().unwrap(),
            manifest_dir.join("examples/sum.c").to_str().unwrap(),
        ])
        .status()
        .expect("cc");
    assert!(status.success(), "failed to build {}", so.display());

    let src = tmp.join("cb_userdata.coil");
    std::fs::write(
        &src,
        r#"
extern "sum" {
    fn sum_with(fn(int x, userdata ud) -> int cb, userdata ud, int n) -> int;
    fn keep_ud_cb(userdata ud, fn(int x, userdata ud) -> int cb);
    fn run_kept(int x) -> int;
}

fn double(int x) -> int {
    return x * 2;
}

fn main() {
    let k = 10;
    let add_k = fn (int x) use (k) => x + k;
    if sum_with(add_k, 3) != 36 {
        panic "closure callback failed";
    }
    if sum_with(double, 3) != 12 {
        panic "function callback through userdata failed";
    }
    let total = 0;
    let i = 0;
    while i < 100 {
        total = total + sum_with(fn (int x) use (i) => x + i, 2);
        i = i + 1;
    }
    if total != 100 * 3 + 2 * 4950 {
        panic "closure per call failed";
    }
    // C keeps the closure: it stays alive while `times` is still used.
    let times = fn (int x) use (k) => x * k;
    keep_ud_cb(times);
    if run_kept(4) != 40 || run_kept(5) != 50 || times(1) != 10 {
        panic "kept closure callback failed";
    }
}
"#,
    )
    .unwrap();
    check(&bin, &tmp, &src);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// C calls Coil callbacks on threads it started itself: each such thread
/// runs them on a runtime of its own, which reads the program's statics as
/// they were when the first C call that can call back began. A panic in
/// one ends the program.
#[cfg(unix)]
#[test]
fn foreign_thread_callbacks() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tmp = std::env::temp_dir().join(format!("coil_cb_foreign_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let so = tmp.join(coil_cli::libraries::platform_shared_lib_filename("fthread"));
    let mut cc = Command::new("cc");
    #[cfg(target_os = "macos")]
    {
        cc.arg("-dynamiclib");
    }
    #[cfg(not(target_os = "macos"))]
    {
        cc.arg("-shared").arg("-fPIC");
    }
    let status = cc
        .args(["-O2", "-o", so.to_str().unwrap()])
        .arg(manifest_dir.join("examples/foreign_thread.c"))
        .arg("-lpthread")
        .status()
        .expect("cc");
    assert!(status.success(), "failed to build {}", so.display());

    let run = |src: &Path, mode: &[&str]| {
        Command::new(&bin)
            .args(mode)
            .args(["--allow-dload", "fthread", "--dload-trusted", "fthread", "--ffi-search-path"])
            .arg(&tmp)
            .arg(src)
            .output()
            .expect("coil run")
    };

    let ok = tmp.join("foreign_ok.coil");
    std::fs::write(
        &ok,
        r#"
extern "fthread" {
    fn call_on_thread(fn(int x) -> int cb, int x) -> int;
    fn sum_on_threads(fn(int x) -> int cb, int threads, int per) -> int;
}

const BASE = 1000;
const NAMES = readonly ["zero", "one", "two"];

fn plus_base(int x) -> int {
    return x + BASE;
}

fn name_len(int x) -> int {
    let s = NAMES[0];
    let i = 1;
    while i <= x % 3 {
        s = s + "," + NAMES[i];
        i = i + 1;
    }
    return s.len();
}

fn main() {
    if call_on_thread(plus_base, 5) != 1005 {
        panic "callback on a foreign thread failed";
    }
    if call_on_thread(name_len, 2) != 12 {
        panic "allocating callback on a foreign thread failed";
    }
    // 4 threads at once, 500 calls each.
    let want = 0;
    let x = 0;
    while x < 2000 {
        want = want + name_len(x);
        x = x + 1;
    }
    if sum_on_threads(name_len, 4, 500) != want {
        panic "concurrent foreign-thread callbacks failed";
    }
}
"#,
    )
    .unwrap();
    for mode in [&[][..], &["-O", "0"][..], &["--engine", "wasm"][..]] {
        let out = run(&ok, mode);
        assert!(
            out.status.success(),
            "{mode:?} failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let out = run_coil_runtime(&bin, &tmp, &ok, "fthread");
    assert!(out.status.success(), "the package failed: {}", String::from_utf8_lossy(&out.stderr));

    let bad = tmp.join("foreign_panic.coil");
    std::fs::write(
        &bad,
        r#"
extern "fthread" {
    fn call_on_thread(fn(int x) -> int cb, int x) -> int;
}

fn boom(int x) -> int {
    if x > 2 {
        panic "boom on a foreign thread";
    }
    return x;
}

fn main() {
    call_on_thread(boom, 3);
    panic "not reached";
}
"#,
    )
    .unwrap();
    let coil_runtime = cfg!(all(target_os = "linux", target_arch = "x86_64")).then(|| run_coil_runtime(&bin, &tmp, &bad, "fthread"));
    for out in [Some(run(&bad, &[])), coil_runtime].into_iter().flatten() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "a panic on a foreign thread must end the program");
        assert!(stderr.contains("boom on a foreign thread"), "panic message missing: {stderr}");
        assert!(!stderr.contains("not reached"), "the program went on after the panic: {stderr}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

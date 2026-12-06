//! `COIL_HASH_SEED` fixes the process's hash seed, and every engine
//! combines part hashes as `machine::hash_seed::combine` does under it:
//! native code inline (reading the seed from its context), the MIR
//! interpreter through the host native. A tuple, a derived `Hash` and
//! `prelude::hash::combine` all agree with the Rust function, and a
//! string's `hash()` with `hash_bytes`.

use std::path::{Path, PathBuf};
use std::process::Command;

use machine::hash_seed::{combine, hash_bytes};

/// `coil test` re-execs `coil-test`; `cargo test -p coil` alone does not build it.
fn ensure_coil_test(coil: &str) {
    let coil = PathBuf::from(coil);
    let helper = coil_cli::sibling_bin(&coil, "coil-test");
    let release = coil.parent().and_then(Path::file_name).is_some_and(|d| d == "release");
    let status = Command::new("cargo")
        .args(["build", "-q", "-p", "coil-test"])
        .args(if release { &["--release"][..] } else { &[] })
        .status()
        .expect("spawn cargo build -p coil-test");
    assert!(status.success() && helper.is_file(), "coil-test missing at {}", helper.display());
}

#[test]
fn every_engine_combines_under_the_env_seed() {
    let seed: u64 = 0x1234_5678_9ABC_DEF0;
    let pair = combine(3, 4, seed);
    let triple = combine(combine(1, 2, seed), 3, seed);
    let some = combine(1, 9, seed);
    let words = ["", "a", "abc", "abcd", "héllo", "exactly8", "a string longer than sixteen bytes"];
    let strings: String = words
        .iter()
        .map(|w| format!("    assert!(black_box(\"{w}\").hash() == {});\n", hash_bytes(w.as_bytes(), seed)))
        .collect();
    let src = format!(
        r#"use tests::assert;
use prelude::hash::combine;

#[derive(Hash, Eq)]
class P {{
    pub x: int,
    pub y: int,
}}

test("the seeded combiner") {{
    assert!(combine(3, 4) == {pair});
    assert!((3, 4).hash() == {pair});
    assert!((1, 2, 3).hash() == {triple});
    assert!(new P(3, 4).hash() == {pair});
    let o: Option<int> = Some(9);
    assert!(o.hash() == {some});
}}

test("the seeded string hash") {{
{strings}}}
"#
    );
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let dir = std::env::temp_dir().join(format!("coil_hash_seed_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("hash_seed.coil"), src).unwrap();
    ensure_coil_test(&bin);
    for engine in ["native", "mir"] {
        let out = Command::new(&bin)
            .env("COIL_HASH_SEED", format!("{seed:#x}"))
            .args(["test", "--engine", engine])
            .arg(&dir)
            .output()
            .expect("coil test");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "--engine {engine}:\n{text}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

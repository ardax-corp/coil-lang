//! Compile time of one function grows about linearly with its size
//! (coil-lang#1393): MIR emit used to rescan the whole function per block
//! (fused-compare and predecessor lookups) and the GC root pass per
//! allocation, so a body 8x longer took ~50x as long.

use std::time::{Duration, Instant};

use compiler::Pipeline;

/// `main` with `n` branches, each allocating.
fn long_main(n: usize) -> String {
    let mut src = String::from("fn main() {\n    let x = 1;\n    let s = \"\";\n");
    for i in 0..n {
        src.push_str(&format!("    if x == {i} {{\n        s = s + \"a\";\n    }}\n"));
    }
    src.push_str("}\n");
    src
}

/// Fastest of three compiles of `src`.
fn compile_time(src: &str) -> Duration {
    (0..3)
        .map(|_| {
            let mut pipeline = Pipeline::new();
            let start = Instant::now();
            pipeline.compile_src(src).expect("compiles");
            start.elapsed()
        })
        .min()
        .unwrap()
}

#[test]
fn one_long_function_compiles_in_about_linear_time() {
    let small = compile_time(&long_main(100));
    let large = compile_time(&long_main(800));
    // Linear is ~8x; the old quadratic passes made it ~50x.
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    assert!(
        ratio < 24.0,
        "800 statements took {large:?}, 100 took {small:?} ({ratio:.1}x)"
    );
}

/// `n` types in a row, each reached twice from the one before, and `n / 2`
/// that all reach each other: the number of paths doubles with each type.
fn shared_types(n: usize) -> String {
    let mut src = String::new();
    for i in 0..n {
        src.push_str(&format!("enum E{i} {{ A(E{next}), B(E{next}), Z }}\n", next = i + 1));
        src.push_str(&format!("enum G{i}<T> {{ A(G{next}<T>), B(G{next}<T>), Z }}\n", next = i + 1));
    }
    src.push_str(&format!("enum E{n} {{ A(int), Z }}\nenum G{n}<T> {{ A(T), Z }}\nenum H {{ G(G0<int>), Z }}\n"));
    let m = n / 2;
    for i in 0..m {
        let variants: Vec<String> = (0..m).map(|j| format!("V{j}(Vec<R{j}>)")).collect();
        src.push_str(&format!("enum R{i} {{ {}, Z }}\n", variants.join(", ")));
        let fields: Vec<String> = (0..m).map(|j| format!("pub f{j}: Option<fn(C{j}) -> int>")).collect();
        src.push_str(&format!("class C{i} {{ {} }}\n", fields.join(", ")));
    }
    src.push_str("fn f(E0 e, H h, R0 r, Vec<C0> cs) -> int { return match e { E0::Z => cs.len(), default => 2, }; }\n");
    src.push_str("fn main() { let _ = f(E0::Z, H::Z, R0::Z, []); }\n");
    src
}

/// A type is checked once, not once for each path to it (#3574).
#[test]
fn types_reached_along_many_paths_compile_in_about_linear_time() {
    let small = compile_time(&shared_types(8));
    let large = compile_time(&shared_types(16));
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
    assert!(ratio < 24.0, "16 types took {large:?}, 8 took {small:?} ({ratio:.1}x)");
}

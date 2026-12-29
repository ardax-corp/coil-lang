//! How long a file takes to compile, for `self-hosted/compiler/tools/bench.py`.
//!
//! `compile_time RUNS FILE...`: a line for each file with the best of `RUNS`
//! in nanoseconds: checked (parsed and typechecked), then compiled to the MIR
//! an archive holds, at `-O 0`.

use compiler::{OptLevel, Pipeline};
use std::path::Path;
use std::time::Instant;

fn best(runs: usize, mut f: impl FnMut()) -> u128 {
    (0..runs)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed().as_nanos()
        })
        .min()
        .expect("a run")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let runs = args.next().and_then(|n| n.parse().ok()).expect("RUNS");
    for file in args {
        let checked = best(runs, || {
            Pipeline::new().typecheck_project(Path::new(&file));
        });
        let compiled = best(runs, || {
            let mut p = Pipeline::new();
            p.set_opt_level(OptLevel::None);
            p.compile_src_from_file(&file).unwrap_or_else(|_| panic!("{file} does not compile"));
        });
        println!("{checked} {compiled}");
    }
}

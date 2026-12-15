//! The strategy's `alloc` and the slab's `refill` compile for the engines
//! that interpret (`docs/internals/memory-in-coil.md`, steps 7c and 9a),
//! for each built-in strategy.

fn bodies(src: &str) -> Vec<compiler::native_mir::NativeBody> {
    compiler::native_mir::without_native_capture(|| {
        compiler::native_mir::start_native_capture();
        let compiled = compiler::Pipeline::new().compile_src(src);
        let bodies = compiler::native_mir::take_native_capture();
        compiled.map(|_| bodies)
    })
    .unwrap_or_else(|e| panic!("{src} does not compile: {e:?}"))
}

#[test]
fn each_strategy_gives_alloc_and_refill_entries() {
    for src in ["fn main() {}", "#[memory(Arena)]\nfn main() {}", "#[memory(MarkSweep)]\nfn main() {}"] {
        let bodies = bodies(src);
        let entries = coil_native::strategy_entry(&bodies);
        let pcs: Vec<u32> = entries.iter().map(|e| e.pc).collect();
        assert!(pcs.contains(&machine::native::STRATEGY_ALLOC_PC), "no alloc entry for {src}");
        assert!(pcs.contains(&machine::native::STRATEGY_REFILL_PC), "no refill entry for {src}");
        // Compiled once a process.
        let again = coil_native::strategy_entry(&bodies);
        assert_eq!(again.len(), entries.len());
        assert!(again.iter().zip(&entries).all(|(a, b)| a.entry as usize == b.entry as usize));
    }
}

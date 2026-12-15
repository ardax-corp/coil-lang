//! The strategy's `alloc` compiles for the engines that interpret
//! (`docs/internals/memory-in-coil.md`, step 7c), for each built-in
//! strategy.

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
fn each_strategy_gives_an_alloc_entry() {
    for src in ["fn main() {}", "#[memory(Arena)]\nfn main() {}", "#[memory(MarkSweep)]\nfn main() {}"] {
        let bodies = bodies(src);
        let entry = coil_native::strategy_entry(&bodies).unwrap_or_else(|| panic!("no strategy entry for {src}"));
        assert_eq!(entry.pc, machine::native::STRATEGY_ALLOC_PC);
        // Compiled once a process.
        let again = coil_native::strategy_entry(&bodies).expect("cached");
        assert_eq!(again.entry as usize, entry.entry as usize);
    }
}

//! The runtime hooks compile for the engines that interpret
//! (`docs/internals/memory-in-coil.md`, steps 7c, 9a and 11), for each built-in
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
fn each_strategy_gives_runtime_entries() {
    for src in ["fn main() {}", "#[memory(Arena)]\nfn main() {}", "#[memory(MarkSweep)]\nfn main() {}", "#[memory(NoFree)]\nfn main() {}"] {
        let bodies = bodies(src);
        let entries = coil_native::strategy_entries(&bodies);
        assert_eq!(entries.iter().map(|e| e.pc).collect::<Vec<_>>(), machine::native::STRATEGY_PCS);
        // Compiled once a process.
        let again = coil_native::strategy_entries(&bodies);
        for (first, next) in entries.iter().zip(again) {
            assert_eq!(first.entry as usize, next.entry as usize);
        }
    }
}

#[test]
fn stack_hooks_guard_and_release_the_exact_mapping() {
    use std::cell::{Cell, RefCell};
    type Pages = extern "C" fn(u64, u64, u64, u64) -> u64;
    type Hook = unsafe extern "C" fn(Pages, usize, usize) -> usize;
    thread_local! {
        static CALLS: RefCell<Vec<(u16, u64, u64, u64)>> = const { RefCell::new(Vec::new()) };
        static MAP: Cell<u64> = const { Cell::new(0) };
        static PROTECT: Cell<bool> = const { Cell::new(false) };
    }
    extern "C" fn pages(id: u64, a: u64, b: u64, c: u64) -> u64 {
        let id = id as u16;
        if id == common::MEM_OS_PAGE_SIZE_ID {
            return 16384;
        }
        CALLS.with_borrow_mut(|calls| calls.push((id, a, b, c)));
        match id {
            common::MEM_OS_MAP_ID => MAP.get(),
            common::MEM_OS_PROTECT_ID => PROTECT.get() as u64,
            _ => 0,
        }
    }

    let entries = coil_native::strategy_entries(&bodies("fn main() {}"));
    // SAFETY: the two pseudo entries have the stack hook C ABI. They
    // pass addresses straight back to pages without dereferencing them.
    let hook = |n: usize| unsafe { std::mem::transmute::<machine::native::NativeEntryFn, Hook>(entries[n].entry) };
    let (stack, free) = (hook(1), hook(2));
    let map = (common::MEM_OS_MAP_ID, 81920, 0, 0);
    let guard = (common::MEM_OS_PROTECT_ID, 32768, 16384, 0);
    let unmap = (common::MEM_OS_UNMAP_ID, 32768, 81920, 0);
    assert_eq!(unsafe { stack(pages, 65536, 0) }, 0);
    assert_eq!(CALLS.take(), [map]);
    MAP.set(32768);
    assert_eq!(unsafe { stack(pages, 65536, 0) }, 0);
    assert_eq!(CALLS.take(), [map, guard, unmap]);
    PROTECT.set(true);
    let addr = unsafe { stack(pages, 65536, 0) };
    assert_eq!(addr, 32768);
    assert_eq!(CALLS.take(), [map, guard]);
    unsafe { free(pages, addr, 65536) };
    assert_eq!(CALLS.take(), [unmap]);
}

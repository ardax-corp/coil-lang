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
fn executable_binding_follows_the_compiled_policy() {
    use common::MemoryStrategy::{Arena, Counting, MarkSweep, NoFree};
    use compiler::native_mir::archive::{decode_executable, encode};

    for policy in [Counting, Arena, MarkSweep, NoFree] {
        let source = format!("#[memory({})]\nfn main() {{}}", policy.type_name());
        let section = encode(&bodies(&source), &Default::default(), &[]);
        decode_executable(&section, policy).expect("matching strategy");
        let other = if policy == MarkSweep { Counting } else { MarkSweep };
        let Err(why) = decode_executable(&section, other) else { panic!("wrong strategy accepted") };
        assert!(why.contains("rebuild"), "{why}");
    }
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

#[test]
fn compiled_table_grows_and_finds_slots_across_segments() {
    use machine::{Heap, ObjInstance, Object};
    let entries = coil_native::strategy_entries(&bodies("fn main() {}"));
    assert_eq!(entries.len(), machine::native::STRATEGY_PCS.len());
    let code = std::sync::Arc::new(machine::native::NativeCode::new(entries, vec![]));
    for nursery in [false, true] {
        let mut heap = Heap::default();
        heap.set_nursery(nursery);
        heap.set_strategy(&code);
        let mut addresses = Vec::new();
        // More than the first 64 chunks. Repeat after teardown to exercise
        // directory levels and chunks returned by the previous heap.
        for _ in 0..160_000 {
            let (o, _) = heap.alloc(ObjInstance::with_type_id_and_fields(5, 1), Object::Instance);
            addresses.push(o.addr());
        }
        assert!(heap.slab_chunk_count() > 64);
        for &addr in addresses.iter().rev() {
            assert!(heap.contains_addr(addr));
            assert!(!heap.contains_addr(addr + 8));
        }
        if !nursery {
            let addr = addresses[42];
            assert_eq!(heap.free_early(addr.into(), false, false, &|_| false), 1);
            assert!(!heap.contains_addr(addr));
            let (o, _) = heap.alloc(ObjInstance::with_type_id_and_fields(5, 1), Object::Instance);
            assert_eq!(o.addr(), addr);
        }
    }
}

#[test]
fn concurrent_heaps_recycle_pages_with_and_without_native_hooks() {
    let entries = coil_native::strategy_entries(&bodies("fn main() {}"));
    let code = std::sync::Arc::new(machine::native::NativeCode::new(entries, vec![]));
    std::thread::scope(|scope| {
        for worker in 0..4 {
            let code = code.clone();
            scope.spawn(move || {
                for round in 0..32 {
                    let mut heap = machine::Heap::default();
                    if (worker + round) % 2 == 0 {
                        heap.set_strategy(&code);
                    }
                    let (obj, _) = heap.alloc(machine::ObjString::from("live"), machine::Object::String);
                    assert!(heap.contains_addr(obj.addr()));
                    assert_eq!(heap.live_object_count(), 1);
                }
            });
        }
    });
}

#[test]
fn scan_respects_release_budget_spares_and_live_slots() {
    use common::memory_layout as l;
    let entries = coil_native::strategy_entries(&bodies("fn main() {}"));
    let index = compiler::macros::SLAB_HOOKS.iter().position(|&s| s == "mem::slab::scan").unwrap() + 3;
    type Scan = unsafe extern "C" fn(*const u64, u64, u64) -> u64;
    // SAFETY: this entry reads a segment and the six-word scan request.
    let scan = unsafe { std::mem::transmute::<machine::native::NativeEntryFn, Scan>(entries[index].entry) };
    let words = |id| machine::layout_value(id) as usize / 4;
    let mut records = vec![0_u32; 5 * words(l::CHUNK_BYTES)];
    for c in records.chunks_exact_mut(words(l::CHUNK_BYTES)) {
        c[words(l::CHUNK_SLOT_SIZE)] = 48;
        c[words(l::CHUNK_FIRST)] = 16;
        c[words(l::CHUNK_END)] = 65536;
    }
    let counts = [1364_u64, 1365, u64::MAX - 1, u64::MAX, 1365];
    let mut empty = [0_u8; 5];
    let mut retired = [0_u8; 5];
    let mut args = [5, counts.as_ptr() as u64, empty.as_mut_ptr() as u64, retired.as_mut_ptr() as u64, 1, 1];
    // SAFETY: all five records are in bounds. No page provider is used.
    let bytes = unsafe { scan(std::ptr::null(), records.as_ptr() as u64, args.as_mut_ptr() as u64) };
    assert_eq!(bytes, 131072);
    assert_eq!(empty, [0, 1, 0, 1, 0]);
    assert_eq!(retired, [0, 1, 0, 0, 0]);
    assert_eq!(&args[4..], &[0, 0]);
}

#[test]
fn nested_region_restore_and_heap_publication() {
    use machine::{Heap, ObjString, Object, published_owner};
    let entries = coil_native::strategy_entries(&bodies("fn main() {}"));
    let code = std::sync::Arc::new(machine::native::NativeCode::new(entries, vec![]));
    let mut heap = Heap::default();
    heap.set_strategy(&code);
    let id = heap.publish_for_threads();
    heap.region_enter();
    let outer = heap.region_alloc(ObjString::from("outer"), Object::String).unwrap().addr();
    assert_eq!(published_owner(outer), Some(id));
    heap.region_enter();
    let inner = heap.region_alloc(ObjString::from("inner"), Object::String).unwrap().addr();
    assert_ne!(outer, inner);
    assert!(heap.in_region_object(outer) && heap.in_region_object(inner));
    heap.region_exit();
    assert!(heap.in_region_object(outer));
    assert!(!heap.in_region_object(inner));
    let next = heap.region_alloc(ObjString::from("next"), Object::String).unwrap().addr();
    assert!(next > outer && next - outer < 65536);
    heap.region_exit();
    assert_eq!(heap.region_depth(), 0);
    assert!(!heap.in_region_object(outer));
    heap.set_rc_counting(true);
    heap.set_rc_frees(true);
    // Cross two page boundaries before the owner processes any frees.
    let mut batch = Vec::new();
    for _ in 0..1025 {
        let (obj, _) = heap.alloc(ObjString::from("remote"), Object::String);
        assert_eq!(obj.rc_count(), 0);
        batch.push(obj.addr());
    }
    std::thread::spawn(move || {
        for addr in batch {
            assert!(machine::remote_free(addr));
        }
    }).join().unwrap();
    assert_eq!(heap.drain_remote_frees(), 1025);
    assert_eq!(heap.drain_remote_frees(), 0);
    drop(heap);
    assert_ne!(published_owner(outer), Some(id));
}

#[test]
fn buffer_resize_keeps_the_old_mapping_on_failure() {
    type Hook = unsafe extern "C" fn(*const u64, u64, u64) -> u64;
    struct Provider {
        first: [u8; 32],
        second: [u8; 64],
        fail: bool,
        freed: Vec<(u64, u64)>,
    }
    unsafe extern "C" fn pages(id: u64, a: u64, b: u64, arg: u64) -> u64 {
        if id == u64::from(common::MEM_COPY_ID) {
            assert!(arg <= 32);
            unsafe { std::ptr::copy_nonoverlapping(b as *const u8, a as *mut u8, arg as usize) };
            return 0;
        }
        let p = unsafe { &mut *(arg as *mut Provider) };
        match id as u16 {
            common::MEM_OS_MAP_ID if p.fail => 0,
            common::MEM_OS_MAP_ID if a <= 32 => p.first.as_mut_ptr() as u64,
            common::MEM_OS_MAP_ID if a <= 64 => p.second.as_mut_ptr() as u64,
            common::MEM_OS_UNMAP_ID => { p.freed.push((a, b)); 0 }
            _ => 0,
        }
    }

    let entries = coil_native::strategy_entries(&bodies("fn main() {}"));
    let hook = |name| {
        let n = common::SLAB_HOOKS.iter().position(|&s| s == name).unwrap() + 3;
        // SAFETY: all three entries take page services and two arguments.
        unsafe { std::mem::transmute::<machine::native::NativeEntryFn, Hook>(entries[n].entry) }
    };
    let alloc = hook("mem::slab::alloc_bytes");
    let resize = hook("mem::slab::realloc_bytes");
    let free = hook("mem::slab::free_bytes");
    let mut p = Provider { first: [42; 32], second: [0; 64], fail: false, freed: Vec::new() };
    let ctx = [pages as *const () as u64, std::ptr::from_mut(&mut p) as u64];
    // SAFETY: the provider and all requests live through the last call.
    unsafe {
        let ptr = alloc(ctx.as_ptr(), 24, 8);
        assert_eq!(ptr, p.first.as_ptr() as u64);
        assert_eq!(resize(ctx.as_ptr(), ptr, [24u64, 32].as_ptr() as u64), ptr);
        let sizes = [32u64, 64];
        p.fail = true;
        assert_eq!(resize(ctx.as_ptr(), ptr, sizes.as_ptr() as u64), 0);
        assert!(p.freed.is_empty());
        p.fail = false;
        let new = resize(ctx.as_ptr(), ptr, sizes.as_ptr() as u64);
        assert_eq!(new, p.second.as_ptr() as u64);
        assert_eq!(&p.second[..32], &p.first);
        free(ctx.as_ptr(), new, 64);
        assert_eq!(p.freed, [(ptr, 32), (new, 64)]);
    }
}

#[test]
fn cycle_pass_preserves_every_live_descendant() {
    type Hook = unsafe extern "C" fn(*const u64, u64, u64) -> u64;
    let entries = coil_native::strategy_entries(&bodies("fn main() {}"));
    let n = common::SLAB_HOOKS.iter().position(|&s| s == "mem::slab::cycle_pass").unwrap() + 3;
    // SAFETY: this is the reserved two-argument strategy entry.
    let pass = unsafe { std::mem::transmute::<machine::native::NativeEntryFn, Hook>(entries[n].entry) };
    // Two disjoint rings. The first object owns the second twice. An
    // external owner or a precise root must save the entire first ring.
    let edges = [1u64, 1, 2, 0, 4, 3];
    for (count, root, expected) in [(1, 0, 0), (2, 0, 3), (1, 1, 3)] {
        let mut rows = [[count, 0u64, 2, 0], [2, 2, 3, 0], [1, 3, 4, root], [1, 4, 5, 0], [1, 5, 6, 0]];
        let mut queue = [0u64; 5];
        let graph = [rows.as_mut_ptr() as u64, edges.as_ptr() as u64, queue.as_mut_ptr() as u64];
        // SAFETY: each row's half-open edge range and every child are
        // in bounds. The scratch queue can hold the entire graph.
        let live = unsafe { pass(std::ptr::null(), graph.as_ptr() as u64, rows.len() as u64) };
        assert_eq!(live, expected);
        assert_eq!(rows[1][0], 0);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row[3] != 0, i < expected as usize);
        }
    }
}

#[test]
fn collector_hooks_respect_span_bounds_and_cleanup_order() {
    type Hook = unsafe extern "C" fn(*const u64, u64, u64) -> u64;
    let entries = coil_native::strategy_entries(&bodies("fn main() {}"));
    let hook = |name| {
        let n = common::SLAB_HOOKS.iter().position(|&s| s == name).unwrap() + 3;
        // SAFETY: all five entries have the two-argument slab signature.
        unsafe { std::mem::transmute::<machine::native::NativeEntryFn, Hook>(entries[n].entry) }
    };
    let ctx = std::ptr::null();
    let words = [1u64, 16, 25, 32, 40, 48];
    let base = words.as_ptr() as u64;
    let mut out = [99u64; 6];
    let dst = out.as_mut_ptr() as u64;
    let stack = [base + 1, base + 47, base + 16, base + 25];
    // SAFETY: the aligned interior is readable and fits in out.
    assert_eq!(unsafe { hook("mem::slab::stack_words")(ctx, stack.as_ptr() as u64, dst) }, 2);
    assert_eq!(out, [16, 40, 99, 99, 99, 99]);

    let kinds = [common::WORD_POINTER, common::WORD_SCALAR, common::WORD_POINTER];
    let span = [base, kinds.as_ptr() as u64, kinds.len() as u64, dst];
    // SAFETY: six words with three known kinds and six output slots.
    assert_eq!(unsafe { hook("mem::slab::root_slots")(ctx, span.as_ptr() as u64, 6) }, 4);
    assert_eq!(out, [2, 3, 4, 5, 99, 99]);

    let bits = [1u64 << 63, 1];
    let mut rows = [[0u64, 2], [63, 1], [64, 0], [64, 3], [64, u64::from(u32::MAX)], [128, 1]];
    let batch = [bits.as_ptr() as u64, 2, rows.as_mut_ptr() as u64];
    // SAFETY: six pairs compact in place. Type 128 lies past the bitmap.
    assert_eq!(unsafe { hook("mem::slab::cycle_seeds")(ctx, batch.as_ptr() as u64, 6) }, 2);
    assert_eq!(rows[0], [1, 3]);

    let mut actions = [[10u64, 0], [20, 2], [30, 0], [40, 1]];
    let mut frame = [0, actions.as_mut_ptr() as u64];
    let schedule = hook("mem::slab::cycle_drops");
    // SAFETY: the second call takes only the compacted prefix.
    assert_eq!(unsafe { schedule(ctx, frame.as_ptr() as u64, 4) }, 2);
    assert_eq!(actions[..2], [[20, 2], [40, 1]]);
    frame[0] = 1;
    assert_eq!(unsafe { schedule(ctx, frame.as_ptr() as u64, 2) }, u64::MAX);

    let mut slot = [0u64; 3];
    let mut head = 88u64;
    let addr = slot.as_mut_ptr() as u64;
    // SAFETY: the slot has space for its first payload word.
    unsafe { hook("mem::slab::free_young")(ctx, std::ptr::from_mut(&mut head) as u64, addr) };
    assert_eq!(head, addr);
    assert_eq!(slot[machine::native::BUMP_FREE_LINK as usize / 8], 88);
}

fn custom_source() -> String {
    let policy = include_str!("../../examples/memory_policy.coil");
    let start = policy.find("#[memory_strategy").unwrap();
    let end = policy.find("#[allocator").unwrap();
    format!("use mem::Strategy;\nuse mem::raw::{{load64, store64}};\nuse prelude::num::wrapping_add;\n{}", &policy[start..end])
}

#[test]
fn managed_slots_call_configured_size_class_methods() {
    use machine::{Heap, ObjInstance, Object};
    let mut counters = [[0u64; 2]; 2];
    let mut programs = Vec::new();
    for pair in &mut counters {
        let src = format!(r#"{}
impl Batch {{
    #[no_alloc]
    pub static fn alloc_old(int table, int unused) -> int {{
        store64(Batch::size, wrapping_add(load64(Batch::size), 1));
        let head = wrapping_add(table, 8);
        let addr = load64(head);
        if addr != 0 {{
            store64(head, load64(wrapping_add(addr, 8)));
        }}
        return addr;
    }}

    #[no_alloc]
    pub static fn free(int table, int addr) -> int {{
        let calls = wrapping_add(Batch::size, 8);
        store64(calls, wrapping_add(load64(calls), 1));
        let head = wrapping_add(table, 8);
        store64(wrapping_add(addr, 8), load64(head));
        store64(head, addr);
        return 0;
    }}
}}
#[allocator(Batch, size = {})]
fn main() {{}}
"#, custom_source(), pair.as_mut_ptr() as usize);
        let bodies = configured_bodies(&src).expect("valid user hooks");
        let entries = coil_native::strategy_entries(&bodies);
        programs.push(std::sync::Arc::new(machine::native::NativeCode::new(entries, vec![])));
    }
    // Both counter arrays outlive both heaps and all calls. A policy-only
    // cache key would send both heaps' events to the first array.
    for code in programs {
        let mut heap = Heap::default();
        heap.set_nursery(false);
        heap.set_strategy(&code);
        let (o, _) = heap.alloc(ObjInstance::with_type_id_and_fields(5, 1), Object::Instance);
        let addr = o.addr();
        assert_eq!(heap.free_early(addr.into(), false, false, &|_| false), 1);
        let (again, _) = heap.alloc(ObjInstance::with_type_id_and_fields(5, 1), Object::Instance);
        assert_eq!(again.addr(), addr);
    }
    assert_eq!(counters, [[2, 1], [2, 1]]);
}

fn configured_bodies(src: &str) -> Option<Vec<compiler::native_mir::NativeBody>> {
    compiler::native_mir::without_native_capture(|| {
        compiler::native_mir::start_native_capture();
        let mut pipeline = compiler::Pipeline::new();
        let mut grants = compiler::HostGrants::deny_all();
        grants.allow_memory.push(String::new());
        pipeline.set_host_grants(grants);
        let result = pipeline.compile_src(src);
        let bodies = compiler::native_mir::take_native_capture();
        result.ok().map(|_| bodies)
    })
}

#[test]
fn allocator_rejects_bad_signatures_and_unsafe_call_contexts() {
    for method in [
        "pub static fn free(int a, int b) -> int { return 0; }",
        "#[no_alloc] pub static fn free(int a) -> int { return 0; }",
        "#[no_alloc] pub static fn alloc_bytes(int a, int b) -> int { return 0; }",
        "#[no_alloc] pub static fn stack(int a) -> int { return 0; }",
        "#[no_alloc] pub static fn next_slot(int a, int b) -> int { return a + b; }",
    ] {
        let src = format!("{}\nimpl Batch {{ {method} }}\n#[allocator(Batch)]\nfn main() {{}}", custom_source());
        assert!(configured_bodies(&src).is_none(), "{method}");
    }
}

#[test]
fn managed_nursery_uses_the_selected_bump_cursor() {
    use machine::{Heap, ObjInstance, Object};
    let mut calls = 0u64;
    let src = format!(r#"{}
impl Batch {{
    #[no_alloc]
    pub static fn alloc(int class, int slot, int size, int type_id) -> int {{
        // Delegate accounting and the allocation to take_young.
        return 0;
    }}

    #[no_alloc]
    pub static fn take_young(int cursor, int slot) -> int {{
        let at = load64(cursor);
        let after = wrapping_add(at, slot);
        if after > load64(wrapping_add(cursor, 8)) {{
            return 0;
        }}
        store64(Batch::size, wrapping_add(load64(Batch::size), 1));
        store64(cursor, after);
        return at;
    }}
}}
#[allocator(Batch, size = {})]
fn main() {{}}
"#, custom_source(), std::ptr::from_mut(&mut calls) as usize);
    let bodies = configured_bodies(&src).expect("bump hooks");
    let section = compiler::native_mir::archive::encode(&bodies, &Default::default(), &[]);
    let (bodies, _) = compiler::native_mir::archive::decode_executable(&section, common::MemoryStrategy::Arena)
        .expect("custom allocator keeps its validated override");
    let entries = coil_native::strategy_entries(&bodies);
    let code = std::sync::Arc::new(machine::native::NativeCode::new(entries, vec![]));
    let mut heap = Heap::default();
    heap.set_nursery(true);
    heap.set_strategy(&code);
    for _ in 0..10 {
        let (o, _) = heap.alloc(ObjInstance::with_type_id_and_fields(5, 1), Object::Instance);
        assert!(heap.contains_addr(o.addr()));
    }
    // A refill provides the first slot. The next nine use the bump.
    assert_eq!(calls, 9);
}

#[test]
fn trace_pass_protects_shared_pinned_and_rooted_descendants() {
    type Hook = unsafe extern "C" fn(*const u64, u64, u64) -> u64;
    let entries = coil_native::strategy_entries(&bodies("fn main() {}"));
    let n = common::SLAB_HOOKS.iter().position(|&s| s == "mem::slab::trace_pass").unwrap() + 3;
    // SAFETY: reserved two-word slab call.
    let trace = unsafe { std::mem::transmute::<machine::native::NativeEntryFn, Hook>(entries[n].entry) };
    let edges = [1u64, 1, 0, 2];
    for flags in [0, 1, 3, 5, 9] {
        let mut rows = [[flags, 0u64, 2, 0], [1, 2, 3, 0], [1, 3, 4, 0]];
        let mut queue = [0u64; 3];
        let graph = [rows.as_mut_ptr() as u64, edges.as_ptr() as u64, queue.as_mut_ptr() as u64];
        // SAFETY: all three edge ranges are in bounds and the queue has
        // room for each row, including the case where no object survives.
        let dead = unsafe { trace(std::ptr::null(), graph.as_ptr() as u64, 3) };
        let expected: &[u64] = if flags == 1 { &[0, 1, 2] } else { &[2] };
        assert_eq!(&queue[..dead as usize], expected);
    }
}

#[test]
fn collector_slots_roots_cleanup_and_release() {
    type Hook = unsafe extern "C" fn(*const u64, u64, u64) -> u64;
    let entries = coil_native::strategy_entries(&bodies("fn main() {}"));
    let hook = |name| {
        let n = common::SLAB_HOOKS.iter().position(|&s| s == name).unwrap() + 3;
        assert_eq!(entries[n].pc, machine::native::STRATEGY_PCS[n]);
        // SAFETY: all five hooks have the reserved two-word signature.
        unsafe { std::mem::transmute::<machine::native::NativeEntryFn, Hook>(entries[n].entry) }
    };
    let slots = hook("mem::slab::owned_slots");
    let discover = hook("mem::slab::discover_roots");
    let cleanup = hook("mem::slab::cleanup_step");
    let release = hook("mem::slab::release_action");
    let edges = hook("mem::slab::release_edges");
    let ctx = std::ptr::null();

    // A tagged payload, a scalar tag, a generic pointer and an
    // ambiguous field. The tag mask is at an unaligned byte offset.
    let mut kinds = vec![4u8, 1, 0, 0, 1, 0];
    kinds.extend_from_slice(&(1u64 << 63).to_le_bytes());
    for tag in [0u64, 63, 64, u64::MAX] {
        let words = [42u64, tag, 42, 42];
        let mut out = [0u64; 4];
        let span = [words.as_ptr() as u64, 0, 0, 2 << 4, kinds.as_ptr() as u64, kinds.len() as u64, out.as_mut_ptr() as u64];
        // SAFETY: the inputs stay live and out has room for every slot.
        let n = unsafe { slots(ctx, span.as_ptr() as u64, 4) };
        let expected: &[u64] = if tag == 63 { &[1, 5, 6] } else { &[5, 6] };
        assert_eq!(&out[..n as usize], expected);
    }
    let ranges = [[16u64, 32, 2], [40, 56, 1], [64, 88, 0]];
    let mut rows = [[1u64, 0, 0, 0]; 3];
    let exact = [17u64, 44];
    let stack = [0u64, 32, 39, 56, 87, 88, u64::MAX];
    let span = [ranges.as_ptr() as u64, rows.as_mut_ptr() as u64, exact.as_ptr() as u64, 2, stack.as_ptr() as u64, 7];
    // SAFETY: the ranges name valid rows, with separate input arrays.
    unsafe { discover(ctx, span.as_ptr() as u64, 3) };
    assert_eq!(rows.map(|r| r[0]), [9, 1, 9]);

    let mut state = [1u64, 0, 3];
    let ptr = state.as_mut_ptr() as u64;
    // SAFETY: the cursor covers the entire state. The action test
    // below passes scalars only.
    let ops = std::array::from_fn::<_, 11, _>(|_| unsafe { cleanup(ctx, ptr, 2) });
    assert_eq!(ops, [1, 1, 1, 2, 3, 3, 4, 5, 5, 5, 0]);
    for (count, flags, expected) in [(0, 0, 1), (0, 1, 2), (0, 2, 2), (1, 1, 0), (0, 4, 0), (0, 8, 0), (0, 16, 0)] {
        assert_eq!(unsafe { release(ctx, count, flags) }, expected);
    }
    let dead = [16u64, 40];
    let mut kids = [16u64, 24, 40, 24, 64];
    let span = [dead.as_ptr() as u64, 2, kids.as_mut_ptr() as u64];
    // SAFETY: sorted dead set, writable edge array with five entries.
    let n = unsafe { edges(ctx, span.as_ptr() as u64, 5) };
    assert_eq!(&kids[..n as usize], &[1, 3, 4]);
}

#[test]
fn cycle_policy_is_a_bounded_scalar_counting_decision() {
    let src = include_str!("../../examples/collector/policy.coil");
    let check = |definition: &str| {
        configured_bodies(&format!("use mem::host::available;\n{definition}\n#[allocator(FanIn)]\nfn main() {{}}"))
    };
    let bodies = check(src).expect("well-typed scalar decision");
    assert!(bodies.iter().any(|b| b.name == "mem::slab::cycle_keep"));
    for body in [
        "return available();",
        "while incoming > 0 { incoming = incoming >> 1; } return false;",
    ] {
        let start = src.find("if owners").unwrap();
        let method = format!("{}{}\n    }}\n}}", &src[..start], body);
        assert!(check(&method).is_none(), "{body}");
    }
    assert!(check(&src.replace("int incoming", "bool incoming")).is_none());
    let arena = format!("{}\nimpl Batch {{ #[no_alloc] pub static fn cycle_keep(int a, int b) -> bool {{ return true; }} }}\n#[allocator(Batch)]\nfn main() {{}}", custom_source());
    assert!(configured_bodies(&arena).is_none());
}

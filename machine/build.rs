//! Compile the reserved Coil slab at build time. The bootstrap heap has
//! neither a program nor a JIT. Native builds link a Cranelift object.
mod bootstrap_bytes;
mod bootstrap_lifetime;
mod bootstrap_native;
mod bootstrap_wasm;
use compiler::native_mir::{self, MirConst, MirFunc, MirInst, MirUnaryOp, Terminator};

// These helpers belong to the linked bootstrap object only.
fn bootstrap_hooks() -> impl Iterator<Item = &'static str> {
    common::SLAB_HOOKS.into_iter().chain(common::BOOTSTRAP_HOOKS)
}

// Shared by the native linker and the wasm function and symbol lists.
// `io::reactor` (src/io/reactor.coil): the async I/O readiness policy,
// emitted as `coil_bootstrap_io_reactor_<name>`.
const IO_REACTOR_HOOKS: [&str; 7] = ["register", "poll_set", "observe", "disarm", "close_handle", "take_ready", "take_token"];

// `task::park` (src/task/park.coil): who owns a task parked on an I/O
// wait, its roots, and which wake ends it, emitted as
// `coil_bootstrap_task_park_<name>`.
const TASK_PARK_HOOKS: [&str; 2] = ["park_wait", "settle_waits"];

fn vector_symbol(name: &str) -> bool {
    name.starts_with("vector_") || name == "rc_vector_release"
}

// Each planner's name in the build input and its `coil_bootstrap_` symbol.
const PRIVATE_PLANS: [(&str, &str); 15] = [
    ("chunk_transition", "rc_chunk_transition"),
    ("detach_level", "rc_detach_level"),
    ("spill_plan", "rc_spill_plan"),
    ("vector_release", "rc_vector_release"),
    ("map_capacity", "rc_map_capacity"),
    ("vector_edit", "vector_edit"),
    ("vector_method", "vector_method"),
    ("vector_convert", "vector_convert"),
    ("vector_edge", "vector_edge"),
    ("vector_run", "vector_run"),
    ("string_growth", "rc_string_growth"),
    ("string_offset", "rc_string_offset"),
    ("string_retention", "rc_string_retention"),
    ("string_join", "rc_string_join"),
    ("worker_plan", "thread_worker_plan"),
];

// One row per observable kind, splitting instance registration. The
// compatibility check protects native inline allocation and existing MIR.
fn resource_birth() {
    println!("cargo:rerun-if-changed=src/memory/counting/resource_birth.coil");
    let src = include_str!("src/memory/counting/resource_birth.coil");
    let rows: [u8; 7] = std::array::from_fn(|i| {
        let facts = [
            ("STRING", i64::from(i == 0)), ("ARRAY", i64::from(i == 1)),
            ("ENUM_VALUE", i64::from(i == 2)), ("FUNCTION", i64::from(i == 3)),
            ("INSTANCE", i64::from(i == 4 || i == 5)), ("REGISTERED", i64::from(i == 5)),
        ];
        let action = compiler::bootstrap_int_constant(src, &facts, "UNCOUNTED")
            .expect("fold resource birth policy");
        u8::try_from(action).unwrap()
    });
    assert_eq!(rows, [1, 1, 1, 1, 1, 0, 0], "incompatible birth policy");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("resource_birth.bin"), rows).unwrap();
}

// Fold a single matching pair so a scope walk needs no new calls,
// temporary ownership or program entries. Reject an incompatible rule.
fn scope_candidate() {
    println!("cargo:rerun-if-changed=src/memory/counting/scope_candidate.coil");
    let source = include_str!("src/memory/counting/scope_candidate.coil");
    let mut key = None;
    for registered in 0..=1 {
        for claimed in 0..=1 {
            let facts = [("REGISTERED", registered), ("CLAIMED", claimed)];
            let schedule = compiler::bootstrap_int_constant(source, &facts, "SCHEDULE")
                .expect("fold scope candidate");
            assert_eq!(schedule, registered * (1 - claimed), "scope candidate contract");
            if schedule == 1 {
                assert!(key.replace([registered as u8, claimed as u8]).is_none());
            }
        }
    }
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("scope_candidate.bin"), key.unwrap()).unwrap();
}

// The thread wait policy (src/thread/wait_policy.coil) for every input,
// `TARGET << 2 | HOST << 1 | HELPED`, as rows of `[POOL, HELP, AFTER]`
// (src/thread_policy.rs).
fn thread_wait_policy() {
    println!("cargo:rerun-if-changed=src/thread/wait_policy.coil");
    let src = include_str!("src/thread/wait_policy.coil");
    let mut table = Vec::with_capacity(24);
    for input in 0..8i64 {
        let facts = [("TARGET", input >> 2), ("HOST", (input >> 1) & 1), ("HELPED", input & 1)];
        for (output, range) in [("POOL", 0..=1), ("HELP", 1..=2), ("AFTER", 0..=2)] {
            let v = compiler::bootstrap_int_constant(src, &facts, output)
                .unwrap_or_else(|| panic!("fold thread wait policy {output}"));
            assert!(range.contains(&v), "thread wait policy {output} = {v} for {facts:?}");
            table.push(v as u8);
        }
    }
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("thread_wait_policy.bin"), table).unwrap();
}

// The thread handle lifecycle (src/thread/handle.coil), one row per
// `EVENT * 6 + STATE * 2 + PARK` (events join, detach, claim; states
// open, joined, detached) as `[NEXT, REPLY]`, and whether a submitted job
// finds a worker free (src/thread/submit.coil), one row per
// `POOL << 2 | STARTED << 1 | FREE` (src/thread_handle.rs).
fn thread_handle_tables() {
    println!("cargo:rerun-if-changed=src/thread/handle.coil");
    println!("cargo:rerun-if-changed=src/thread/submit.coil");
    let src = include_str!("src/thread/handle.coil");
    let mut table = Vec::with_capacity(36);
    for event in 0..3i64 {
        for state in 0..3i64 {
            for park in 0..2i64 {
                let facts = [
                    ("JOIN", i64::from(event == 0)),
                    ("DETACH", i64::from(event == 1)),
                    ("CLAIM", i64::from(event == 2)),
                    ("JOINED", i64::from(state == 1)),
                    ("DETACHED", i64::from(state == 2)),
                    ("PARK", park),
                ];
                for (output, range) in [("NEXT", 0..=2), ("REPLY", 0..=4)] {
                    let v = compiler::bootstrap_int_constant(src, &facts, output)
                        .unwrap_or_else(|| panic!("fold thread handle {output}"));
                    assert!(range.contains(&v), "thread handle {output} = {v} for {facts:?}");
                    table.push(v as u8);
                }
            }
        }
    }
    let room_src = include_str!("src/thread/submit.coil");
    for input in 0..8i64 {
        let facts = [("POOL", input >> 2), ("STARTED", (input >> 1) & 1), ("FREE", input & 1)];
        let v = compiler::bootstrap_int_constant(room_src, &facts, "ROOM").expect("fold thread submit ROOM");
        assert!((0..=1).contains(&v), "thread submit ROOM = {v} for {facts:?}");
        table.push(v as u8);
    }
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("thread_handle.bin"), table).unwrap();
}

fn main() {
    // wasm with threads (#3519): wasm32-wasip1-threads, where stable rustc
    // sets no `target_feature = "atomics"`, so the triple says it; and a
    // runner built with atomics (Emscripten's threaded one, on nightly).
    println!("cargo:rustc-check-cfg=cfg(coil_wasm_threads)");
    let atomics = std::env::var("CARGO_CFG_TARGET_FEATURE").is_ok_and(|f| f.split(',').any(|f| f == "atomics"));
    if std::env::var("TARGET").is_ok_and(|t| t == "wasm32-wasip1-threads") || atomics {
        println!("cargo:rustc-cfg=coil_wasm_threads");
    }
    scope_candidate();
    thread_wait_policy();
    println!("cargo:rerun-if-changed=src/thread/channel_policy.coil");
    let channel = include_str!("src/thread/channel_policy.coil");
    let poll = (0..4).map(|i| {
        let facts = [("EMPTY", i >> 1), ("CLOSED", i & 1)];
        compiler::bootstrap_int_constant(channel, &facts, "POLL").expect("fold channel poll")
    }).collect::<Vec<_>>();
    assert_eq!(poll, [0, 0, 1, 2], "incompatible channel protocol");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("channel_poll.bin"), poll.into_iter().map(|v| v as u8).collect::<Vec<_>>()).unwrap();
    thread_handle_tables();
    println!("cargo:rerun-if-changed=src/memory/counting/container_limits.coil");
    let limits = include_str!("src/memory/counting/container_limits.coil");
    let load = compiler::bootstrap_int_constant(limits, &[], "MAP_LOAD_SHIFT")
        .expect("fold map load threshold");
    // Existing archives inline the half-full guard. A change needs a
    // coordinated compatibility decision before accepting those images.
    assert_eq!(load, 1);
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let lookahead = compiler::bootstrap_int_constant(limits, &[], "VECTOR_LOOKAHEAD")
        .expect("fold vector release lookahead");
    assert!((0..=1).contains(&lookahead));
    std::fs::write(out.join("container_limits.bin"), [load as u8, lookahead as u8]).unwrap();
    // Fold the sealed methods with the same evaluator used by lowering.
    // Refuse incompatible profiles before linking an archive consumer.
    let mut values = Vec::new();
    for strategy in common::MemoryStrategy::ALL {
        assert_eq!(values.len(), usize::from(strategy.code()) * 5);
        values.extend(compiler::bootstrap_memory_capabilities(strategy).values().map(u8::from));
    }
    std::fs::write(out.join("strategy_caps.bin"), values).unwrap();
    resource_birth();
    string_classes();
    string_intern();
    string_release();
    release_pending();
    tagged_transfers();
    field_transfers();
    leaf_placement();
    child_worklist();
    map_transfers();
    park_transfers();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../compiler/src/prelude");
    println!("cargo:rustc-check-cfg=cfg(coil_linked_system_bytes)");
    println!("cargo:rustc-check-cfg=cfg(coil_linked_system_pages)");
    println!("cargo:rustc-check-cfg=cfg(coil_linked_windows_pages)");
    println!("cargo:rerun-if-changed=bootstrap_lifetime.rs");
    println!("cargo:rerun-if-changed=src/lifetime.coil");
    println!("cargo:rustc-check-cfg=cfg(coil_linked_lifetime)");
    println!("cargo:rerun-if-changed=bootstrap_bytes.rs");
    println!("cargo:rerun-if-changed=src/memory/bytes_unix64.coil");
    println!("cargo:rerun-if-changed=src/memory/pages_unix64.coil");
    println!("cargo:rerun-if-changed=src/memory/pages_linux.coil");
    println!("cargo:rerun-if-changed=src/memory/pages_darwin.coil");
    println!("cargo:rerun-if-env-changed=COIL_DESKTOP_MEMORY");
    println!("cargo:rerun-if-changed=src/memory/bytes_windows64.coil");
    println!("cargo:rerun-if-changed=src/memory/pages_windows64.coil");
    println!("cargo:rerun-if-env-changed=COIL_TEST_WINDOWS_BYTES");
    println!("cargo:rerun-if-changed=bootstrap_native.rs");
    println!("cargo:rerun-if-changed=bootstrap_wasm.rs");
    println!("cargo:rerun-if-changed=../coil-wasm/src/enc.rs");
    println!("cargo:rerun-if-changed=src/memory/vector.coil");
    println!("cargo:rerun-if-changed=src/memory/counting/spill.coil");
    println!("cargo:rerun-if-changed=src/memory/slab/lifecycle.coil");
    println!("cargo:rerun-if-changed=src/memory/string_storage.coil");
    println!("cargo:rerun-if-changed=src/thread/startup.coil");
    println!("cargo:rerun-if-changed=src/io/reactor.coil");
    println!("cargo:rerun-if-changed=src/task/park.coil");
    let (bodies, bytes, lifetime) = std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(|| {
            native_mir::start_native_capture();
            let mut pipeline = compiler::Pipeline::new();
            // Keep both private release planning and the shared slab helpers
            // in the build-time capture. User programs do not carry them.
            pipeline.set_keep_fns_in(Some(std::sync::Arc::new(|path: &str| {
                path == "<coil>/mem/slab.coil" || path.ends_with("<input>.coil")
            })));
            // `io::reactor` works on host tables through `mem::raw`.
            let mut grants = compiler::HostGrants::default();
            grants.allow_memory.push(String::new());
            pipeline.set_host_grants(grants);
            pipeline
                .compile_src(concat!(
                    include_str!("src/memory/counting/container_limits.coil"),
                    include_str!("src/memory/counting/spill.coil"), "\n",
                    include_str!("src/memory/slab/lifecycle.coil"), "\n",
                    include_str!("src/memory/string_storage.coil"), "\n",
                    include_str!("src/thread/startup.coil"), "\n",
                    include_str!("src/io/reactor.coil"), "\n",
                    include_str!("src/task/park.coil"), "\n", include_str!("src/memory/vector.coil")
                ))
                .expect("compile bootstrap slab");
            let bodies = native_mir::take_native_capture();
            let target = std::env::var("TARGET").unwrap();
            let bytes = bootstrap_bytes::platform(&target).map(|p| (p, bootstrap_bytes::compile(p)));
            let lifetime = common::supports_linked_lifetime(&target).then(bootstrap_lifetime::compile);
            (bodies, bytes, lifetime)
        })
        .unwrap()
        .join()
        .unwrap();
    let hooks: Vec<_> = bootstrap_hooks()
        .map(|name| {
            let f = &bodies
                .iter()
                .find(|b| b.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
                .mir;
            assert_eq!(f.params.len(), 2);
            f
        })
        .collect();
    let plans = PRIVATE_PLANS.map(|(name, _)| {
        let suffix = format!("::{name}");
        let f = bodies.iter().find(|b| b.name == name || b.name.ends_with(&suffix))
            .unwrap_or_else(|| panic!("missing bootstrap planner {name}"));
        assert_eq!(f.mir.params.len(), 2);
        &f.mir
    });
    let io_reactor = IO_REACTOR_HOOKS.map(|name| {
        let f = bodies.iter().find(|b| b.name == name)
            .unwrap_or_else(|| panic!("missing io::reactor hook {name}"));
        assert_eq!(f.mir.params.len(), 2);
        &f.mir
    });
    let task_park = TASK_PARK_HOOKS.map(|name| {
        let f = bodies.iter().find(|b| b.name == name)
            .unwrap_or_else(|| panic!("missing task::park hook {name}"));
        assert_eq!(f.mir.params.len(), 2);
        &f.mir
    });
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    if std::env::var("CARGO_CFG_TARGET_ARCH").unwrap() == "wasm32" {
        let runtime: Vec<_> = io_reactor.iter().chain(&task_park).copied().collect();
        bootstrap_wasm::emit(&hooks, &plans, &runtime, &out);
    } else {
        let mut m = bootstrap_native::module(&std::env::var("TARGET").unwrap());
        let mut vectors = bootstrap_native::module(&std::env::var("TARGET").unwrap());
        for f in hooks {
            bootstrap_native::emit(&mut m, f, f.name.strip_prefix("mem::slab::").unwrap());
        }
        for ((_, symbol), plan) in PRIVATE_PLANS.into_iter().zip(plans) {
            let module = if vector_symbol(symbol) { &mut vectors } else { &mut m };
            bootstrap_native::emit(module, plan, symbol);
        }
        for (name, hook) in IO_REACTOR_HOOKS.into_iter().zip(io_reactor) {
            bootstrap_native::emit(&mut m, hook, &format!("io_reactor_{name}"));
        }
        for (name, hook) in TASK_PARK_HOOKS.into_iter().zip(task_park) {
            bootstrap_native::emit(&mut m, hook, &format!("task_park_{name}"));
        }
        let system = bytes.map(|(platform, bytes)| {
            let mut system = bootstrap_native::module(&std::env::var("TARGET").unwrap());
            bootstrap_bytes::emit(&mut system, platform, &bytes);
            println!("cargo:rustc-cfg=coil_linked_system_bytes");
            if matches!(platform, bootstrap_bytes::Platform::Windows) {
                println!("cargo:rustc-cfg=coil_linked_windows_pages");
            } else {
                println!("cargo:rustc-cfg=coil_linked_system_pages");
            }
            system
        });
        if let Some(lifetime) = lifetime {
            bootstrap_lifetime::emit(&mut m, &lifetime);
            println!("cargo:rustc-cfg=coil_linked_lifetime");
        }
        bootstrap_native::finish(m, vectors, system, &out);
    }
}

// Lower the private Coil adapter to one matching fact pair. Verify
// compatibility with release_action before emitting it for any target.
fn release_pending() {
    println!("cargo:rerun-if-changed=src/memory/counting/release_pending.coil");
    let source = include_str!("src/memory/counting/release_pending.coil");
    let mut key = None;
    for registered in 0..=1 {
        for claimed in 0..=1 {
            let facts = [("REGISTERED", registered), ("CLAIMED", claimed)];
            let pending = compiler::bootstrap_int_constant(source, &facts, "PENDING")
                .expect("fold release pending fact");
            assert_eq!(pending, registered * (1 - claimed), "release_action bit zero");
            if pending == 1 {
                assert!(key.replace([registered as u8, claimed as u8]).is_none());
            }
        }
    }
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("release_pending.bin"), key.unwrap()).unwrap();
}

// Verify every batch, including tails padded with nonterminal lanes.
// A plan may neither lose a local last owner nor revisit a foreign edge.
fn child_worklist() {
    println!("cargo:rerun-if-changed=src/memory/counting/child_worklist.coil");
    let source = include_str!("src/memory/counting/child_worklist.coil");
    let mut bytes = Vec::new();
    for mask in 0..16i64 {
        let facts = [("A", mask & 1), ("B", mask >> 1 & 1), ("C", mask >> 2 & 1), ("D", mask >> 3)];
        let schedule = compiler::bootstrap_int_constant(source, &facts, "PLAN")
            .expect("fold resolved child worklist");
        let mut plan = u16::try_from(schedule).expect("bounded worklist plan");
        bytes.extend_from_slice(&plan.to_le_bytes());
        for lane in 0..4 {
            if mask & (1 << lane) != 0 {
                assert_eq!(plan & 15, lane + 1, "child worklist order");
                plan >>= 4;
            }
        }
        assert_eq!(plan, 0, "extra child worklist entry");
    }
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("child_worklist.bin"), bytes).unwrap();
}

fn leaf_placement() {
    println!("cargo:rerun-if-changed=src/memory/counting/leaf_placement.coil");
    let source = include_str!("src/memory/counting/leaf_placement.coil");
    let table: [u8; 8] = std::array::from_fn(|i| {
        let leaf = (i >> 2) as i64;
        let action = (i & 3) as i64;
        let immediate = compiler::bootstrap_int_constant(source, &[("LEAF", leaf), ("ACTION", action)], "IMMEDIATE")
            .expect("fold leaf placement");
        assert!(matches!(immediate, 0 | 1));
        if immediate == 1 {
            assert_eq!((leaf, action), (1, 1), "unsafe immediate release");
        }
        immediate as u8
    });
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("leaf_placement.bin"), table).unwrap();
}

// Compile each scalar row once on the build host, including cross builds.
// A bad policy must fail the build before any executable can use it.
fn field_transfers() {
    println!("cargo:rerun-if-changed=src/memory/counting/field_transfer.coil");
    let source = include_str!("src/memory/counting/field_transfer.coil");
    let table: [u8; 6] = std::array::from_fn(|i| {
        let occupied = i as i64 / 3;
        let frame = i64::from(!i.is_multiple_of(3));
        let direct = i64::from(i % 3 == 2);
        let plan = compiler::bootstrap_int_constant(source, &[("FRAME", frame), ("DIRECT", direct), ("OCCUPIED", occupied)], "PLAN")
            .expect("fold inline field transfer");
        assert!((0..8).contains(&plan));
        assert_eq!(plan & 2, 2 * occupied);
        assert_eq!((plan & 1) + direct, 1);
        assert_eq!((plan >> 2) + direct, frame);
        plan as u8
    });
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("field_transfers.bin"), table).unwrap();
}

fn map_transfers() {
    println!("cargo:rerun-if-changed=src/memory/counting/map_transfer.coil");
    let source = include_str!("src/memory/counting/map_transfer.coil");
    let table: [u8; 8] = std::array::from_fn(|i| {
        let key = i as i64 & 1;
        let value = (i >> 1) as i64 & 1;
        let append = (i >> 2) as i64;
        let facts = [("KEY", key), ("VALUE", value), ("APPEND", append)];
        let plan = compiler::bootstrap_int_constant(source, &facts, "PLAN")
            .expect("fold map slot ownership");
        // No key displacement. Only an append may add net owners.
        assert!((0..8).contains(&plan));
        assert_eq!(plan & 1, key * append);
        assert_eq!((plan >> 1) & 1, value);
        assert_eq!(((plan >> 1) & 1) - (plan >> 2), value * append);
        plan as u8
    });
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("map_transfers.bin"), table).unwrap();
}

fn tagged_transfers() {
    println!("cargo:rerun-if-changed=src/memory/counting/tagged_transfer.coil");
    let source = include_str!("src/memory/counting/tagged_transfer.coil");
    let table: [u8; 8] = std::array::from_fn(|i| {
        let old = i as i64 & 1;
        let new = (i >> 1) as i64 & 1;
        let same = (i >> 2) as i64;
        let facts = [("OLD", old), ("NEW", new), ("SAME", same)];
        let plan = compiler::bootstrap_int_constant(source, &facts, "PLAN")
            .expect("fold tagged owner transition");
        let carry = (plan >> 2) & 1;
        assert!((0..8).contains(&plan) && carry <= same);
        assert_eq!((plan & 1) + carry, new);
        assert_eq!(((plan >> 1) & 1) + carry, old);
        plan as u8
    });
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("tagged_transfers.bin"), table).unwrap();
}

// Build a single action byte per stop, independent of frame size.
fn park_transfers() {
    println!("cargo:rerun-if-changed=src/memory/counting/park_transfer.coil");
    let source = include_str!("src/memory/counting/park_transfer.coil");
    let table: [u8; 32] = std::array::from_fn(|i| {
        let bit = |k: usize| ((i >> k) & 1) as i64;
        let facts = [("YIELDED", bit(0)), ("COMPLETE", bit(1)), ("CLEANUP", bit(2)), ("REGISTERED", bit(3)), ("WAIT", bit(4))];
        let plan = compiler::bootstrap_int_constant(source, &facts, "PLAN")
            .expect("fold parked frame ownership");
        assert!((0..8).contains(&plan));
        assert_eq!(plan >> 2, bit(4) * bit(1) * (1 - bit(0)), "only complete waits lend a task root");
        assert_eq!(plan & 1, bit(0) * bit(1) * (1 - bit(4)), "only complete yields publish");
        assert_eq!(bit(3) + ((plan >> 1) & 1), (bit(2) * (1 - bit(4))).max(bit(3)), "only generators register for close");
        plan as u8
    });
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("park_transfers.bin"), table).unwrap();
}

// Fold all four string length classes once. Each engine and the native
// short-string lowering read the same Coil policy, including cross builds.
fn string_classes() {
    println!("cargo:rerun-if-changed=src/memory/string_classes.coil");
    let src = include_str!("src/memory/string_classes.coil");
    let columns = ["COPY", "DECODE", "SLICE", "SHARED_SLICE", "JOIN", "SHARED_JOIN"];
    let mut rows = [[0u8; 6]; 4];
    let fold = |class: usize, name: &str| {
        let facts = [
            ("SMALL", i64::from(class == 0)),
            ("LARGE", i64::from(class >= 2)),
            ("WIDE", i64::from(class == 3)),
        ];
        compiler::bootstrap_int_constant(src, &facts, name).expect("fold Coil string storage")
    };
    let inline = fold(0, "INLINE_BYTES");
    let sliceable = fold(0, "SLICEABLE_BYTES");
    assert!((0..=30).contains(&inline) && (inline + 1..=i64::from(i32::MAX)).contains(&sliceable));
    for (class, row) in rows.iter_mut().enumerate() {
        for (column, name) in columns.iter().enumerate() {
            let action = fold(class, name);
            assert!((0..=5).contains(&action));
            assert!(action != 0 || class == 0);
            assert!(class != 3 || action == 1);
            assert!(action != 3 || column == 3);
            assert!(action != 4 || column == 5);
            assert!(action != 5 || column == 4);
            row[column] = action as u8;
        }
    }
    assert_eq!(rows[0], [0; 6], "native short strings must be inline");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("string_classes.rs"), format!(
        "pub(super) const INLINE: usize = {inline};\npub(super) const SLICEABLE: usize = {sliceable};\nconst ROWS: [[u8; 6]; 4] = {rows:?};\n"
    )).unwrap();
}

// Check the complete program before use, including live and weak rows.
// The generated bytes have no target ABI or pointer-size dependency.
fn string_release() {
    let src = compiler::macros::STRING_RELEASE_SOURCE;
    let mut direct = [0u8; 16];
    let rows: [u8; 8] = std::array::from_fn(|i| {
        let bit = |k: usize| ((i >> k) & 1) as i64;
        let mut facts = [("LIVE", bit(0)), ("WEAK", bit(1)), ("INTERNED", bit(2)), ("INLINE", 0)];
        for inline in 0..=1 {
            facts[3].1 = inline as i64;
            let action = compiler::bootstrap_int_constant(src, &facts, "DIRECT")
                .expect("fold direct nursery release");
            assert!(action == 0 || (action == 3 && i == 0 && inline == 1), "invalid direct release");
            direct[i | (inline << 3)] = action as u8;
        }
        let plan = compiler::bootstrap_int_constant(src, &facts, "PLAN")
            .expect("fold string release schedule");
        let mut pending = plan;
        if bit(0) != 0 {
            assert_eq!(pending, 0, "live string cannot be retired");
        } else {
            for step in [1, 2] {
                if bit(step) != 0 {
                    assert_eq!(pending & 3, step as i64, "missing string cleanup");
                    pending >>= 2;
                }
            }
            assert_eq!(pending, 3, "one terminal release");
        }
        plan as u8
    });
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("string_release.bin"), rows).unwrap();
    std::fs::write(out.join("string_direct.bin"), direct).unwrap();
}

fn string_intern() {
    println!("cargo:rerun-if-changed=src/memory/string_intern.coil");
    let src = include_str!("src/memory/string_intern.coil");
    let fold = |i: usize, name| {
        let bit = |k: usize| ((i >> k) & 1) as i64;
        let facts = [
            ("HIT", bit(0)), ("MANAGED", bit(1)), ("YOUNG", bit(2)), ("FOREIGN", bit(3)),
            ("COUNTED", bit(4)), ("TRACED", bit(5)), ("SHARING", bit(6)),
        ];
        compiler::bootstrap_int_constant(src, &facts, name).expect("fold Coil intern policy")
    };
    let mut plans = [0u8; 16];
    let mut cache = [0u8; 8];
    for i in 0..128 {
        let plan = fold(i, "PLAN");
        let target = fold(i, "CACHE");
        let request = i & 15;
        let mode = i >> 4;
        // Never replace a live identity or link foreign/nursery storage.
        assert!(match plan {
            1 => request & 1 != 0,
            2 => request & 1 == 0,
            3 => request == 2,
            _ => false,
        });
        // A raw cache word must survive every collection and every
        // receiving thread. Never publish a thread-local pointer.
        assert!(match target {
            0 => mode == 0,
            1 => mode < 4,
            2 => mode >= 4,
            _ => false,
        });
        if mode == 0 { plans[request] = plan as u8; }
        if request == 0 { cache[mode] = target as u8; }
        assert_eq!(plans[request], plan as u8);
        assert_eq!(cache[mode], target as u8);
    }
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("string_intern.bin"), plans).unwrap();
    std::fs::write(out.join("string_cache.bin"), cache).unwrap();
}

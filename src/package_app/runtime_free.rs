//! An independent final link. Runtime kits contain a Rust runtime and
//! link inputs, not the SDK headers needed for this ABI adapter.
use super::*;
use coil_native::runtime_free::empty_vector;
use compiler::native_mir::NativeBody;

pub(super) fn package(
    pipeline: &Pipeline,
    program: &ArchivedProgram,
    bodies: Vec<NativeBody>,
    link: &LinkInputs,
    output: &str,
) -> Result<(), String> {
    let target = link.target;
    // Text known at package time folds first, so a result `main` reports
    // its `Err` as a literal panic.
    let mut bodies = bodies;
    let mut strings = program.strings.to_vec();
    let identities = coil_native::runtime_free::literals::identities(&bodies);
    for body in &mut bodies {
        coil_native::runtime_free::literals::fold(&mut body.mir, &identities, &mut strings);
    }
    let roots: Vec<u32> = bodies
        .iter()
        .filter(|b| b.name == "main")
        .filter_map(|b| b.entry.map(|l| l.0))
        .collect();
    coil_native::runtime_free::literals::discarded_results(&mut bodies, &roots);
    let platform = match target.triple {
        "x86_64-unknown-linux-gnu" => "-DRF_GNU",
        "x86_64-apple-darwin" => "-DRF_INTEL",
        "aarch64-apple-darwin" => "-DRF_ARM",
        "x86_64-pc-windows-gnu" => "-DRF_WIN",
        _ => return Err(format!("unsupported target {target}")),
    };
    let debug = pipeline.program_debug_full();
    let named = |id, name: &str| {
        debug
            .fn_symbols
            .iter()
            .any(|s| s.body_id == id && s.name == name)
    };
    if !program.main.is_some_and(|id| named(id, "main")) {
        return Err("expected main".into());
    }
    // Only the direct Linux context provider consumes this callback. Keep
    // all other exports outside the strict executable profile.
    let task_entry = match program.exports.as_slice() {
        [] => None,
        [entry] if entry.symbol == "coil_task_entry"
            && target.triple == "x86_64-unknown-linux-gnu"
            && link.statics.iter().any(|s| s.stem == "context") =>
        {
            let export = entry.exported().ok_or("invalid task entry signature")?;
            if !export.sig.params.is_empty() || export.sig.ret != common::ExportType::Void {
                return Err("expected extern fn coil_task_entry() returning unit".into());
            }
            let mut matches = bodies.iter().filter(|b| b.name == export.function);
            let body = matches.next().ok_or("missing task entry body")?;
            if matches.next().is_some() || !body.mir.params.is_empty() {
                return Err("ambiguous or invalid task entry body".into());
            }
            Some(body.entry.ok_or("missing task entry label")?)
        }
        _ => return Err("unsupported strict export".into()),
    };
    let symbols = pipeline.extern_symbols();
    let mut imports = Vec::new();
    for (lib, name) in &symbols {
        let stem = machine::dload_request_stem(lib);
        let libc = lib == "c"
            && pipeline.host_grants().allow_libc
            && matches!(name.as_str(), "getchar" | "putchar");
        if !libc
            && !link.statics.iter().any(|s| s.stem == stem)
            && !link.shared.iter().any(|s| s.stem == stem)
        {
            return Err(format!(
                "unresolved extern {lib}::{name}: a direct native link is required"
            ));
        }
        if symbols.iter().any(|(other, s)| s == name && other != lib) {
            return Err(format!("ambiguous extern {name}"));
        }
        imports.push(name.as_str());
    }
    if link.statics.iter().any(|s| {
        !symbols
            .iter()
            .any(|(lib, _)| machine::dload_request_stem(lib) == s.stem)
    }) {
        return Err("native inputs require matching linked declarations".into());
    }
    let mut startup = coil_native::runtime_free::Startup {
        task_entry,
        debug: debug.clone(),
        allow_blocks: target.triple == "x86_64-unknown-linux-gnu"
            && symbols.iter().any(|(lib, name)| {
                name == "calloc" && symbols.iter().any(|(l, n)| n == "free" && l == lib)
            }),
        // The pinned native getter returns the static C callback address.
        // Driver-thread callbacks stay native throughout messenger lifetime.
        validation_callback: link.statics.iter().any(|s| s.stem == "mainspring")
            && symbols.iter().any(|(lib, name)| {
                name == "ms_gfx_validation_callback" && machine::dload_request_stem(lib) == "mainspring"
            }),
        vulkan_loader: target.triple == "x86_64-unknown-linux-gnu"
            && symbols.iter().any(|(lib, name)| {
                name == "vkGetInstanceProcAddr" && machine::dload_request_stem(lib) == "vulkan"
            }) && link.shared.iter().any(|s| s.stem == "vulkan"),
        sdl_owner: target.triple == "x86_64-unknown-linux-gnu"
            && symbols.iter().any(|(_, name)| name == "SDL_free")
            && symbols
                .iter()
                .filter(|(_, name)| {
                    matches!(
                        name.as_str(),
                        "SDL_free"
                            | "SDL_GetPrefPath"
                            | "SDL_GetClipboardText"
                            | "SDL_memcpy"
                            | "SDL_strlen"
                    )
                })
                .all(|(lib, _)| machine::dload_request_stem(lib) == "SDL3"),
        gnu_decimal: target.triple == "x86_64-unknown-linux-gnu",
        allow_children: target.triple == "x86_64-unknown-linux-gnu"
            && pipeline.host_grants().allow_exec,
        layouts: program.struct_layouts.clone(),
        ..Default::default()
    };

    let mut initialized = std::collections::BTreeSet::new();
    let mut stores = Vec::new();
    let mut part = 0;
    for (step, op) in program.startup.iter().enumerate() {
        match *op {
            common::StartupOp::Call { entry } if named(entry, "__finalizer_setup") => {
                if step != 0 {
                    return Err("unexpected finalizer setup order".into());
                }
                let setup = bodies
                    .iter()
                    .find(|b| b.name == "__finalizer_setup")
                    .ok_or("missing finalizer setup")?;
                startup.registry = coil_native::runtime_free::Registry::decode(&setup.mir, &bodies)
                    .ok_or("invalid finalizer setup")?;
            }
            common::StartupOp::Init { entry, slot } => {
                if !initialized.insert(slot) {
                    return Err("duplicate static initialization".into());
                }
                let body = bodies
                    .iter()
                    .find(|b| named(entry, &b.name))
                    .ok_or("missing static initializer")?;
                if let Some(value) = literal_initializer(&body.mir) {
                    match value {
                        Literal::Word(bits) => {
                            startup.scalars.insert(slot, bits);
                        }
                        Literal::Text(idx) => {
                            startup.text.insert(slot, idx);
                        }
                    }
                    continue;
                }
                if register_buffer(
                    &mut startup,
                    slot,
                    program.static_slot_count,
                    &body.mir,
                    &bodies,
                ) {
                    continue;
                }
                if constructor(&body.mir, &bodies).is_some_and(empty_vector) {
                    startup.empty_vectors.insert(slot);
                    continue;
                }
                if let Some(fields) = startup.empty_fields(&body.mir, &bodies) {
                    startup.groups.insert(slot, fields);
                    continue;
                }
                if let Some(strings) = literal_table(&body.mir, &program.strings) {
                    register_text(&mut startup, slot, strings)?;
                    continue;
                }
                let data = constant_table(&body.mir)
                    .or_else(|| constructor(&body.mir, &bodies).and_then(constant_table))
                    .ok_or_else(|| {
                        format!(
                            "unsupported static initializer {} at slot {slot}",
                            body.name
                        )
                    })?;
                startup.tables.insert(slot, data);
            }
            common::StartupOp::Call { entry }
                if imports.is_empty() && named(entry, "__module_setup") =>
            {
                let setup = bodies
                    .iter()
                    .find(|b| b.name == "__module_setup")
                    .ok_or("missing vector setup")?;
                if buffer_setup(
                    &setup.mir,
                    program.static_slot_count,
                    &bodies,
                    &mut startup,
                    &mut initialized,
                )? {
                    continue;
                }
                let (slot, init) = vector_setup(&setup.mir, &bodies)
                    .ok_or("unsupported effectful static initializer")?;
                if !initialized.insert(slot) || startup.vector_init.is_some() {
                    return Err("duplicate static initialization".into());
                }
                startup.empty_vectors.insert(slot);
                startup.vector_init = Some(init);
            }
            common::StartupOp::Call { entry } if !imports.is_empty() => {
                // The frontend emits Load and Declare stores in declaration order.
                // A static initializer would also call a Coil body. Never discard it.
                let name = if part == 0 {
                    "__module_setup".to_owned()
                } else {
                    format!("__module_setup_part{part}")
                };
                if !named(entry, &name) {
                    return Err(format!("unsupported startup call {entry:?}"));
                }
                let setup = bodies
                    .iter()
                    .find(|b| b.name == name)
                    .ok_or("missing module setup")?;
                for block in &setup.mir.blocks {
                    let mut rest = block.insts.as_slice();
                    while let Some((i, tail)) = rest.split_first() {
                        if let Some(slot) =
                            buffer_store(rest, program.static_slot_count, &bodies, &mut startup)
                        {
                            if !initialized.insert(slot) {
                                return Err("duplicate shared buffer initialization".into());
                            }
                            rest = &rest[2..];
                            continue;
                        }
                        rest = tail;
                        use compiler::native_mir::MirInst::*;
                        match i {
                            StoreStatic { slot, .. } => stores.push(*slot),
                            String { .. }
                            | Const { .. }
                            | LoadStatic { .. }
                            | Ffi { .. }
                            | Alloc { .. }
                            | GcBarrier { .. }
                            | MatchPayload { .. }
                            | ProductLoad { .. }
                            | Panic { .. } => (),
                            Call { target, .. } => {
                                let callee = bodies
                                    .iter()
                                    .find(|b| b.entry == Some(*target))
                                    .map_or("<missing>", |b| b.name.as_str());
                                return Err(format!(
                                    "unsupported initializer in {name}: call to {callee} ({target:?})"
                                ));
                            }
                            _ => return Err(format!("unsupported initializer in {name}: {i:?}")),
                        }
                    }
                }
                part += 1;
            }
            common::StartupOp::Restore { at } => {
                let snap = common::HeapSnapshot::decode(
                    program
                        .constants
                        .get(at as usize..)
                        .ok_or("invalid snapshot")?,
                )
                .map_err(|_| "invalid startup snapshot")?;
                for (slot, word) in snap.statics {
                    if !initialized.insert(slot) {
                        return Err("duplicate static initialization".into());
                    }

                    if let common::SnapWord::Raw(bits) = word {
                        startup.scalars.insert(slot, bits);
                        continue;
                    }
                    let common::SnapWord::Ref {
                        index,
                        err_bit: false,
                    } = word
                    else {
                        return Err(format!("unsupported startup slot {slot}"));
                    };
                    if matches!(snap.objects.get(index as usize),Some(common::SnapObject::Bytes(bytes)) if bytes.is_empty())
                    {
                        startup.tables.insert(slot, (1, vec![]));
                        continue;
                    }
                    if let Some(common::SnapObject::Array {
                        elem_kind: 2,
                        words,
                    }) = snap.objects.get(index as usize)
                    {
                        let entries = words
                            .iter()
                            .map(|word| match word {
                                common::SnapWord::Ref {
                                    index,
                                    err_bit: false,
                                } => match snap.objects.get(*index as usize) {
                                    Some(common::SnapObject::String(s)) => Some(s.clone()),
                                    _ => None,
                                },
                                _ => None,
                            })
                            .collect::<Option<Vec<_>>>()
                            .ok_or("unsupported reference table")?;
                        register_text(&mut startup, slot, entries)?;
                        continue;
                    }
                    let (width, words) = match snap.objects.get(index as usize) {
                        Some(common::SnapObject::Lanes {
                            k: 2,
                            tag_mask: 0,
                            words,
                        }) => (2, words),
                        Some(common::SnapObject::Array {
                            elem_kind: 1,
                            words,
                        }) => (1, words),
                        _ => return Err(format!("unsupported startup object at slot {slot}")),
                    };
                    let data = words
                        .iter()
                        .map(|w| match w {
                            common::SnapWord::Raw(n) => Ok(*n),
                            _ => Err("managed table element"),
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    if !data.len().is_multiple_of(width) {
                        return Err("invalid table snapshot".into());
                    }
                    startup.tables.insert(slot, (width, data));
                }
            }
            _ => return Err(format!("unsupported startup step {op:?}")),
        }
    }

    if !startup.empty_vectors.is_empty() && pipeline.memory() != common::MemoryStrategy::Counting {
        return Err("static vector ownership requires counting".into());
    }
    let mut slots = Vec::new();
    let mut libraries = std::collections::BTreeMap::new();
    let mut stores = stores.into_iter();
    for (lib, _) in &symbols {
        let handle = match libraries.entry(lib) {
            std::collections::btree_map::Entry::Occupied(e) => *e.get(),
            std::collections::btree_map::Entry::Vacant(e) => {
                *e.insert(stores.next().ok_or("missing library slot")?)
            }
        };
        slots.push([
            handle,
            stores.next().ok_or("missing function slot")?,
            stores.next().ok_or("missing address slot")?,
        ]);
    }
    if stores.next().is_some() {
        return Err("unexpected module setup stores".into());
    }
    let mut mains = bodies.iter().filter(|b| b.name == "main");
    let main = mains.next().ok_or("missing main")?;
    if mains.next().is_some() || !main.mir.params.is_empty() {
        return Err("expected one argument-free main".into());
    }

    let coil_native::runtime_free::PackageObject {
        bytes: object,
        workers: count,
        literals,
        retry_output,
        process_text,
        children,
        metadata,
        directory,
        wall_time,
        blocks,
        string_hash,
        float_text,
        mkdir,
        files,
    } = coil_native::runtime_free::object(
        target.triple,
        main.mir.clone(),
        &bodies,
        &imports,
        &slots,
        &strings,
        &startup,
    )?;
    let tables = &startup.tables;
    // Emit only compiler-owned names, in the same order as the object.
    let mut adapter = String::new();
    if task_entry.is_some() {
        adapter.push_str("#define COIL_STACK_CONTEXT 1\n");
    }
    if startup.sdl_owner {
        adapter.push_str("#define RF_SDL_OWNER 1\n");
    }
    if startup.vector_init.is_some() {
        adapter.push_str("#define RF_VECTOR_INIT 1\n");
    }
    if !startup.channels.is_empty() {
        let [a, b, c, d] = machine::thread::CHANNEL_POLL;
        adapter.push_str(&format!(
            "#define RF_CHANNELS {}\n#define RF_CHANNEL_POLL {{{a},{b},{c},{d}}}\n",
            startup.channels.len()
        ));
    }
    if files {
        adapter.push_str("#define RF_FILES 1\n");
    }
    if mkdir {
        adapter.push_str("#define RF_MKDIR 1\n");
    }
    if float_text {
        adapter.push_str("#define RF_FLOAT_TEXT 1\n");
    }
    if string_hash {
        adapter.push_str("#define RF_STRING_HASH 1\n");
    }
    if blocks {
        adapter.push_str("#define RF_BLOCKS 1\n");
    }
    if wall_time {
        adapter.push_str("#define RF_WALL_TIME 1\n");
    }
    if directory {
        adapter.push_str("#define RF_DIRECTORY 1\n");
    }
    if directory || files {
        // Linux file and directory errors use the hosted IoError discriminants.
        // Only the target C compiler supplies the errno constants.
        for (i, name) in common::BUILTIN_IO_ERROR_VARIANTS.iter().enumerate() {
            adapter.push_str(&format!("#define RF_IO_{name} {i}\n"));
        }
    }
    if metadata {
        adapter.push_str("#define RF_METADATA 1\n");
    }
    if children {
        adapter.push_str("#define RF_CHILD 1\n");
    }
    if process_text {
        adapter.push_str("#define RF_PROCESS 1\n");
    }
    if retry_output {
        adapter.push_str("#define RF_RETRY_OUTPUT 1\n");
    }
    if !startup.buffers.is_empty() {
        adapter.push_str("#define RF_STATIC_SAMPLES 1\n");
    }
    adapter.push_str(include_str!("runtime_free.c"));
    if let Some(last) = startup.scalars.keys().next_back() {
        let storage = if startup.buffers.is_empty() {
            ""
        } else {
            "_Atomic "
        };
        adapter.push_str(&format!(
            "static {storage}uint64_t words[{}] = {{",
            u64::from(*last) + 1
        ));
        for (slot, bits) in &startup.scalars {
            adapter.push_str(&format!("[{slot}]=UINT64_C({bits}),"));
        }
        if startup.buffers.is_empty() {
            adapter.push_str("};\nint64_t rf_get_word(int64_t i){return (int64_t)words[i];}\nint64_t rf_set_word(int64_t i,int64_t v){words[i]=(uint64_t)v;return 0;}\n");
        } else {
            adapter.push_str("};\nint64_t rf_atomic_address(int64_t i){return (int64_t)(intptr_t)&words[i];}\nint64_t rf_get_word(int64_t i){return (int64_t)atomic_load_explicit(&words[i], memory_order_relaxed);}\nint64_t rf_set_word(int64_t i,int64_t v){atomic_store_explicit(&words[i], (uint64_t)v, memory_order_relaxed);return 0;}\n");
        }
    }
    if !literals.is_empty() {
        adapter.push_str("int64_t rf_literal(int64_t i) { static const char *const pool[] = {");
        for literal in &literals {
            adapter.push('"');
            for byte in literal.bytes() {
                adapter.push_str(&format!("\\{byte:03o}"));
            }
            adapter.push_str("\",");
        }
        adapter.push_str("}; return (intptr_t)pool[i]; }\n");
    }
    for (slot, (width, words)) in tables {
        adapter.push_str(&format!(
            "static const uint64_t data_{slot}[] = {{{},{width},",
            words.len() / width
        ));
        for word in words {
            adapter.push_str(&format!("UINT64_C({word}),"));
        }
        adapter.push_str("};\n");
    }
    adapter.push_str("int64_t rf_table(int64_t slot) { switch (slot) {");
    for slot in tables.keys() {
        adapter.push_str(&format!("case {slot}: return (intptr_t)data_{slot};"));
    }
    adapter.push_str("default: abort(); } }\n");
    let mut table = String::new();
    for i in 0..count {
        adapter.push_str(&format!(
            "extern int64_t coil_bootstrap_rf_worker_{i}(int64_t);\n"
        ));
        table.push_str(&format!("coil_bootstrap_rf_worker_{i},"));
    }
    if count > 0 {
        adapter.push_str(&format!("static Worker worker_at(int64_t i) {{ static const Worker workers[] = {{{table}}}; return workers[i]; }}\n"));
    }
    let key = format!("CC_{}", target.triple.replace('-', "_"));
    let cc = std::env::var_os(&key)
        .or_else(|| {
            target
                .is_host()
                .then(|| std::env::var_os("CC").unwrap_or_else(|| "cc".into()))
        })
        .ok_or_else(|| format!("set {key} to a C driver configured with the target SDK"))?;
    let dir = link_dir()?;
    let result = (|| {
        let exe = dir.join("app.exe");
        let mut cmd = std::process::Command::new(cc);
        let src = dir.join("adapter.c");
        let obj = dir.join("program.o");
        fs::write(&src, adapter).map_err(|e| e.to_string())?;
        fs::write(&obj, object).map_err(|e| e.to_string())?;
        cmd.args(["-std=c11", "-O2", platform]);
        if string_hash && platform == "-DRF_GNU" {
            cmd.arg("-D_DEFAULT_SOURCE");
        }
        if metadata && platform == "-DRF_GNU" {
            // O_PATH for descriptor-relative directory operations.
            cmd.arg("-D_GNU_SOURCE");
        } else if (files || wall_time) && platform == "-DRF_GNU" {
            cmd.arg("-D_POSIX_C_SOURCE=200809L");
        }
        if count == 0 {
            cmd.arg("-DRF_SINGLE");
        }
        if !literals.is_empty() || count == 0 {
            cmd.arg("-DRF_TEXT");
            if platform == "-DRF_WIN" {
                cmd.arg("-municode");
            }
        }
        if matches!(link.strip, StripSymbols::All) {
            cmd.arg(if target.os == crate::target::Os::Macos {
                "-Wl,-x"
            } else {
                "-s"
            });
        }
        if target.os == crate::target::Os::Linux {
            cmd.arg("-pthread");
        }
        let link = cmd
            .arg(src)
            .arg(obj)
            .args(link.statics.iter().map(|s| &s.path))
            .args(shared_cc_args(&link.shared))
            .args(&link.args)
            .arg("-o")
            .arg(&exe)
            .output()
            .map_err(|e| format!("{cmd:?}: {e}"))?;
        if !link.status.success() {
            return Err(format!(
                "{cmd:?}: {}",
                String::from_utf8_lossy(&link.stderr)
            ));
        }
        fs::copy(exe, output).map_err(|e| e.to_string())?;
        make_executable(Path::new(output));
        Ok(())
    })();
    let _ = fs::remove_dir_all(dir);
    result
}

// The frontend can leave pure tables as individual Init steps when another
// initializer cannot be folded. Accept only literal, reference-free words or pairs.
fn constant_table(f: &compiler::native_mir::MirFunc) -> Option<(usize, Vec<u64>)> {
    use compiler::native_mir::{MirAllocKind, MirConst, MirInst::*, Terminator};
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let [
        words @ ..,
        Alloc {
            dest,
            kind,
            elems,
            kinds,
        },
        GcBarrier {
            dest: result,
            object,
            ..
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    let width = match (kind, kinds) {
        (
            MirAllocKind::Lanes {
                tag_mask: 0,
                more: 0,
            },
            0,
        ) => 2,
        (MirAllocKind::Array, 1) => 1,
        (MirAllocKind::Array, 3) if elems.is_empty() => 1,
        _ => return None,
    };
    if f.cleanup.is_some()
        || !f.params.is_empty()
        || dest != object
        || words.len() != elems.len()
        || !words.len().is_multiple_of(width)
        || !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==result && more.is_empty())
    {
        return None;
    }
    let data = words
        .iter()
        .zip(elems)
        .map(|(i, v)| match i {
            Const {
                dest,
                c: MirConst::I64(n),
            } if dest == v => Some(*n as u64),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some((width, data))
}

// Only a zero-argument wrapper returning exactly the result of a direct
// call may stand in for an initializer. Inspect the callee, never its name.
fn constructor<'a>(
    f: &compiler::native_mir::MirFunc,
    bodies: &'a [NativeBody],
) -> Option<&'a compiler::native_mir::MirFunc> {
    use compiler::native_mir::{MirInst::*, MirTy, Terminator};
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let [
        Call {
            dest,
            target,
            args,
            dest_hi: None,
            dest_more,
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    if !f.params.is_empty()
        || f.cleanup.is_some()
        || f.ret_ty != Some(MirTy::HeapRef)
        || !args.is_empty()
        || !dest_more.is_empty()
        || !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if dest==v && more.is_empty())
    {
        return None;
    }
    Some(&bodies.iter().find(|b| b.entry == Some(*target))?.mir)
}

// A module with an effectful initializer stores its result at startup.
// Preserve the complete control flow up to construction. No earlier slot
// may be published, read, or overwritten by the initializer.
fn vector_setup(
    setup: &compiler::native_mir::MirFunc,
    bodies: &[NativeBody],
) -> Option<(u32, compiler::native_mir::MirFunc)> {
    use compiler::native_mir::{MirConst, MirInst::*, MirTy, Terminator};
    let [b] = setup.blocks.as_slice() else {
        return None;
    };
    let [
        Call {
            dest,
            target,
            args,
            dest_hi: None,
            dest_more,
        },
        StoreStatic { slot, value, .. },
        Const {
            dest: zero,
            c: MirConst::I64(0),
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    if setup.cleanup.is_some()
        || !setup.params.is_empty()
        || dest != value
        || !args.is_empty()
        || !dest_more.is_empty()
        || !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==zero && more.is_empty())
    {
        return None;
    }
    let mut f = constructor(
        &bodies.iter().find(|b| b.entry == Some(*target))?.mir,
        bodies,
    )?
    .clone();
    if f.cleanup.is_some() || !f.params.is_empty() || f.ret_ty != Some(MirTy::HeapRef) {
        return None;
    }
    let mut returns = 0;
    for b in &mut f.blocks {
        if b.insts
            .iter()
            .any(|i| matches!(i, LoadStatic { .. } | StoreStatic { .. }))
        {
            return None;
        }
        if let Terminator::Return {
            lo: Some(v),
            hi: None,
            more,
        } = b.term.as_ref()?
        {
            let last = b.insts.last_mut()?;
            let Call {
                dest,
                target,
                args,
                dest_hi: None,
                dest_more,
            } = last
            else {
                return None;
            };
            if v != dest
                || !more.is_empty()
                || !args.is_empty()
                || !dest_more.is_empty()
                || !empty_vector(&bodies.iter().find(|b| b.entry == Some(*target))?.mir)
            {
                return None;
            }
            f.types[v.index()] = MirTy::I64;
            *last = Const {
                dest: *v,
                c: MirConst::I64(0),
            };
            returns += 1;
        }
    }
    f.ret_ty = Some(MirTy::I64);
    (returns > 0).then_some((*slot, f))
}

enum Literal {
    Word(u64),
    Text(u32),
}
fn literal_initializer(f: &compiler::native_mir::MirFunc) -> Option<Literal> {
    use compiler::native_mir::{MirConst, MirInst::Const, MirTy, Terminator};
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let [i] = b.insts.as_slice() else { return None };
    let (dest, literal) = match (f.ret_ty, i) {
        (
            Some(MirTy::Bool),
            Const {
                dest,
                c: MirConst::Bool(v),
            },
        ) => (dest, Literal::Word(u64::from(*v))),
        (
            Some(MirTy::I64),
            Const {
                dest,
                c: MirConst::I64(v),
            },
        ) => (dest, Literal::Word(*v as u64)),
        (
            Some(MirTy::F64),
            Const {
                dest,
                c: MirConst::F64(v),
            },
        ) => (dest, Literal::Word(*v)),
        (Some(MirTy::HeapRef), compiler::native_mir::MirInst::String { dest, idx }) => {
            (dest, Literal::Text(*idx))
        }
        _ => return None,
    };
    if !f.params.is_empty()
        || f.cleanup.is_some()
        || !matches!(&b.term,Some(Terminator::Return{lo:Some(v), hi:None, more}) if v==dest && more.is_empty())
    {
        return None;
    }
    Some(literal)
}

// Store only validated literal ordinals. Reuse the same bounds-checked
// lane accessor as scalar tables without exposing the indices as integers.
fn register_text(
    startup: &mut coil_native::runtime_free::Startup,
    slot: u32,
    entries: Vec<String>,
) -> Result<(), String> {
    if entries.is_empty() || entries.iter().any(|s| s.contains('\0')) {
        return Err("unsupported literal table".into());
    }
    let start = startup.literals.len() as u64;
    startup.literals.extend(entries);
    startup.text_tables.insert(slot);
    startup
        .tables
        .insert(slot, (1, (start..startup.literals.len() as u64).collect()));
    Ok(())
}
fn literal_table(f: &compiler::native_mir::MirFunc, pool: &[String]) -> Option<Vec<String>> {
    use compiler::native_mir::{MirAllocKind, MirInst, Terminator};
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let [
        entries @ ..,
        MirInst::Alloc {
            dest,
            kind: MirAllocKind::Array,
            elems,
            kinds: 2,
        },
        MirInst::GcBarrier {
            object,
            dest: result,
            ..
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    if f.cleanup.is_some()
        || !f.params.is_empty()
        || dest != object
        || entries.len() != elems.len()
        || !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==result && more.is_empty())
    {
        return None;
    }
    entries
        .iter()
        .zip(elems)
        .map(|(i, v)| match i {
            MirInst::String { dest, idx } if dest == v => pool.get(*idx as usize).cloned(),
            _ => None,
        })
        .collect()
}

fn register_buffer(
    startup: &mut coil_native::runtime_free::Startup,
    slot: u32,
    count: u32,
    wrapper: &compiler::native_mir::MirFunc,
    bodies: &[NativeBody],
) -> bool {
    let f = constructor(wrapper, bodies).unwrap_or(wrapper);
    slot < count
        && (startup.register_buffer(slot, count, f, bodies).is_some()
            || startup.register_channel(slot, f))
}

// A pure, fresh allocation and its adjacent publication form one startup
// operation. Keep these stores out of the native library binding sequence.
fn buffer_store(
    insts: &[compiler::native_mir::MirInst],
    count: u32,
    bodies: &[NativeBody],
    startup: &mut coil_native::runtime_free::Startup,
) -> Option<u32> {
    use compiler::native_mir::MirInst::*;
    let [
        Call {
            dest,
            target,
            args,
            dest_hi: None,
            dest_more,
        },
        StoreStatic { slot, value, .. },
        ..,
    ] = insts
    else {
        return None;
    };
    if dest != value || !args.is_empty() || !dest_more.is_empty() {
        return None;
    }
    let wrapper = &bodies.iter().find(|b| b.entry == Some(*target))?.mir;
    register_buffer(startup, *slot, count, wrapper, bodies).then_some(*slot)
}

fn buffer_setup(
    setup: &compiler::native_mir::MirFunc,
    count: u32,
    bodies: &[NativeBody],
    startup: &mut coil_native::runtime_free::Startup,
    initialized: &mut std::collections::BTreeSet<u32>,
) -> Result<bool, String> {
    use compiler::native_mir::{MirConst, MirInst::*, Terminator};
    let [b] = setup.blocks.as_slice() else {
        return Ok(false);
    };
    let [
        stores @ ..,
        Const {
            dest: zero,
            c: MirConst::I64(0),
        },
    ] = b.insts.as_slice()
    else {
        return Ok(false);
    };
    if setup.cleanup.is_some()
        || !setup.params.is_empty()
        || stores.is_empty()
        || !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==zero && more.is_empty())
    {
        return Ok(false);
    }
    let mut stores = stores;
    let mut first = true;
    while !stores.is_empty() {
        let Some(slot) = buffer_store(stores, count, bodies, startup) else {
            if first {
                return Ok(false);
            }
            return Err("unsupported mixed shared buffer initializer".into());
        };
        if !initialized.insert(slot) {
            return Err("duplicate shared buffer initialization".into());
        }
        first = false;
        stores = &stores[2..];
    }
    Ok(true)
}

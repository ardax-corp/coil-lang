//! The part of the embedding C API (`coil.h`, docs/internals/embedding.md)
//! every runtime library offers, linked (`coil-rt`) or loading (`coil-load`).

/// Define the shared embedding C functions in the calling crate, a static
/// library whose crate graph has `machine`: defined there, they are that
/// library's own exported symbols.
#[macro_export]
macro_rules! embed_api {
    () => {
        /// Limit `rt`'s heap to `bytes` (0: no limit). A call that outgrows it, after
        /// a full collection, panics with "heap limit exceeded".
        ///
        /// # Safety
        /// `rt` is a live runtime with no call running on it.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn coil_runtime_set_heap_limit(rt: *mut ::machine::Embedded, bytes: u64) {
            // SAFETY: as the caller promises.
            if let Some(e) = unsafe { rt.as_mut() } {
                e.set_heap_limit((bytes != 0).then_some(bytes as usize));
            }
        }

        /// Run the program's remaining finalizers, join its threads and free the
        /// runtime. Detaches it from this thread. Null does nothing.
        ///
        /// # Safety
        /// `rt` is null or a runtime `coil_runtime_new` or `coil_runtime_load`
        /// returned and not yet freed,
        /// with no call running on it.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn coil_runtime_free(rt: *mut ::machine::Embedded) {
            if rt.is_null() {
                return;
            }
            if ::machine::embed::attached() == rt {
                ::machine::embed::attach(std::ptr::null_mut());
            }
            // SAFETY: as the caller promises.
            unsafe { Box::from_raw(rt) }.shutdown();
        }

        /// 1 if a call into `rt` (or its startup) panicked since the last
        /// `coil_runtime_clear_panic`, else 0. A panicked runtime runs no more Coil.
        ///
        /// # Safety
        /// `rt` is a live runtime.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn coil_runtime_panicked(rt: *const ::machine::Embedded) -> i32 {
            // SAFETY: as the caller promises.
            i32::from(unsafe { rt.as_ref() }.is_some_and(::machine::Embedded::panicked))
        }

        /// Let calls into `rt` run again after a panic.
        ///
        /// # Safety
        /// `rt` is a live runtime.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn coil_runtime_clear_panic(rt: *mut ::machine::Embedded) {
            // SAFETY: as the caller promises.
            if let Some(e) = unsafe { rt.as_mut() } {
                e.clear_panic();
            }
        }

        /// Make `rt` the runtime this thread's calls run on. The host makes sure
        /// only one thread calls into a runtime at a time.
        ///
        /// # Safety
        /// `rt` is a live runtime.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn coil_thread_attach(rt: *mut ::machine::Embedded) {
            ::machine::embed::attach(rt);
        }

        /// Detach this thread's runtime.
        #[unsafe(no_mangle)]
        pub extern "C" fn coil_thread_detach() {
            ::machine::embed::attach(std::ptr::null_mut());
        }

        /// What went wrong last on this thread, or null. Valid until the next error.
        #[unsafe(no_mangle)]
        pub extern "C" fn coil_last_error() -> *const std::ffi::c_char {
            ::machine::embed::last_error()
        }

        /// Release handle `h`, which an `extern fn` returned: its object loses the
        /// host's hold, and is freed once nothing else holds it. Any thread may
        /// release one. `0` (no handle) does nothing. Returns 1, or 0 when `h` was
        /// not a live handle.
        #[unsafe(no_mangle)]
        pub extern "C" fn coil_handle_release(h: u64) -> i32 {
            if h == 0 {
                return 1;
            }
            if !::machine::embed::release_handle(h) {
                ::machine::embed::set_last_error(&format!("coil_handle {h} is not a live handle"));
                return 0;
            }
            let e = ::machine::embed::attached();
            if !e.is_null() {
                // SAFETY: an attached runtime is live until `coil_runtime_free` detaches it.
                unsafe { (*e).drop_released() };
            }
            1
        }

        /// The C entry of `rt`'s `extern fn` named `name`, or null: cast it to its
        /// type. For a loaded program, valid until `rt` reloads or is freed.
        ///
        /// # Safety
        /// `rt` is a live runtime; `name` is a NUL-terminated string.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn coil_runtime_lookup(rt: *const ::machine::Embedded, name: *const std::ffi::c_char) -> *const std::ffi::c_void {
            if name.is_null() {
                return std::ptr::null();
            }
            // SAFETY: as the caller promises.
            let (Some(e), Ok(name)) = (unsafe { rt.as_ref() }, unsafe { std::ffi::CStr::from_ptr(name) }.to_str()) else {
                return std::ptr::null();
            };
            e.export(name).map_or(std::ptr::null(), |f| f as *const std::ffi::c_void)
        }

        /// Write `rt`'s numbers to `out`.
        ///
        /// # Safety
        /// `rt` is a live runtime; `out` is null or points to a `coil_stats`.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn coil_runtime_stats(rt: *const ::machine::Embedded, out: *mut ::machine::embed::EmbedStats) {
            // SAFETY: as the caller promises.
            if let (Some(e), Some(out)) = (unsafe { rt.as_ref() }, unsafe { out.as_mut() }) {
                *out = e.stats();
            }
        }

        /// Run `rt`'s cycle collector and the `drop`s due now (between
        /// frames, say). 1, or 0 when a call is running on it or it panicked.
        ///
        /// # Safety
        /// `rt` is a live runtime.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn coil_runtime_collect(rt: *mut ::machine::Embedded) -> i32 {
            // SAFETY: as the caller promises.
            unsafe { rt.as_mut() }.map_or(0, |e| i32::from(e.collect()))
        }

        /// Whether allocation pressure runs `rt`'s cycle collector (1, the
        /// default) or only `coil_runtime_collect` does (0). Objects no cycle
        /// holds are freed when let go either way.
        ///
        /// # Safety
        /// `rt` is a live runtime with no call running on it.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn coil_runtime_set_auto_collect(rt: *mut ::machine::Embedded, on: i32) {
            // SAFETY: as the caller promises.
            if let Some(e) = unsafe { rt.as_mut() } {
                e.set_auto_collect(on != 0);
            }
        }

        /// Install the process-wide host byte allocator before first use.
        ///
        /// # Safety
        /// See machine::host_allocator::install for callback obligations.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn coil_set_buffer_allocator(
            alloc: Option<::machine::host_allocator::Allocate>,
            resize: Option<::machine::host_allocator::Resize>,
            free: Option<::machine::host_allocator::Free>,
            user: *mut std::ffi::c_void,
        ) -> i32 {
            let (Some(alloc), Some(resize), Some(free)) = (alloc, resize, free) else {
                ::machine::embed::set_last_error("coil_set_buffer_allocator needs all three callbacks");
                return 0;
            };
            if !unsafe { ::machine::host_allocator::install(alloc, resize, free, user) } {
                ::machine::embed::set_last_error("coil_set_buffer_allocator: allocator already in use");
                return 0;
            }
            1
        }

        /// Map Coil's heap chunks with the host's allocator: `map(len, user)`
        /// returns `len` zeroed bytes aligned to 4096 (null: out of memory),
        /// `unmap(ptr, len, user)` takes them back; both may be called from
        /// any thread. Call it before the first runtime starts. 1, or 0 when
        /// it is too late or an allocator was set already.
        #[unsafe(no_mangle)]
        pub extern "C" fn coil_set_chunk_allocator(
            map: Option<unsafe extern "C" fn(usize, *mut std::ffi::c_void) -> *mut u8>,
            unmap: Option<unsafe extern "C" fn(*mut u8, usize, *mut std::ffi::c_void)>,
            user: *mut std::ffi::c_void,
        ) -> i32 {
            let (Some(map), Some(unmap)) = (map, unmap) else {
                ::machine::embed::set_last_error("coil_set_chunk_allocator needs both functions");
                return 0;
            };
            if !::machine::set_chunk_allocator(::machine::ChunkAllocator { map, unmap, user }) {
                ::machine::embed::set_last_error("coil_set_chunk_allocator: a heap chunk was already mapped, or an allocator was set");
                return 0;
            }
            1
        }

        /// Every later runtime starts its threads (reactor workers, spares,
        /// the resolver) through `start`, which runs `entry(arg)` on a new
        /// thread of the host's and returns 0 (non-zero: it cannot). Call it
        /// before the first runtime starts. 1, or 0 when one was set already.
        #[unsafe(no_mangle)]
        pub extern "C" fn coil_set_thread_starter(
            start: Option<::machine::host_threads::StartThreadFn>,
            user: *mut std::ffi::c_void,
        ) -> i32 {
            let Some(start) = start else {
                ::machine::embed::set_last_error("coil_set_thread_starter needs a function");
                return 0;
            };
            if !::machine::host_threads::set_thread_starter(::machine::host_threads::ThreadStarter { start, user }) {
                ::machine::embed::set_last_error("coil_set_thread_starter: a thread starter was set already");
                return 0;
            }
            1
        }

        /// The worker count of every runtime this process starts: 1 to 512,
        /// or 0 for none (a spawned thread runs when it is joined, auto-par
        /// on the calling thread). Before the first runtime: 1, or 0 when
        /// too late.
        #[unsafe(no_mangle)]
        pub extern "C" fn coil_set_worker_threads(n: u32) -> i32 {
            if !::machine::host_threads::set_worker_threads(n as usize) {
                ::machine::embed::set_last_error("coil_set_worker_threads: a runtime already started, or it was set");
                return 0;
            }
            1
        }

        /// Coil handlers for signal `sig` are fed by the host, which calls
        /// `coil_signal_deliver` for each arrival: registering one installs no
        /// OS handler, so the host's own handler stays. 1, or 0 for a signal
        /// no handler may take (`SIGKILL`, a fault) or the platform lacks.
        #[unsafe(no_mangle)]
        pub extern "C" fn coil_signal_forward(sig: i32) -> i32 {
            match ::machine::signals::forward(sig) {
                Ok(()) => 1,
                Err(_) => {
                    ::machine::embed::set_last_error("coil_signal_forward: no handler may take this signal here");
                    0
                }
            }
        }

        /// Run the Coil handlers registered for `sig`, on the runtime's signal
        /// thread, as if it had arrived: 1, or 0 when Coil code registered
        /// none. Safe to call from a signal handler.
        #[unsafe(no_mangle)]
        pub extern "C" fn coil_signal_deliver(sig: i32) -> i32 {
            i32::from(::machine::signals::deliver(sig))
        }

        /// -1 while no Coil handler asked the program to stop; once one did
        /// (and the running calls unwound, their defers run), the exit status
        /// it asked for: its `Action::Exit` code, or `128 + n` for
        /// `Action::Default` on signal `n`. Ending the process is the host's.
        #[unsafe(no_mangle)]
        pub extern "C" fn coil_signal_stop_status() -> i32 {
            ::machine::signals::stop_status().unwrap_or(-1)
        }
    };
}

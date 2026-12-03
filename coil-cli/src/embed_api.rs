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

    };
}

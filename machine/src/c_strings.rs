//! `ffi_take_c_string` (archive 8.25): the result of an `#[owned]` extern
//! function, a C string the caller frees, copied into a Coil string and
//! then freed with the library's own free function or `free`.

use std::ffi::{CStr, c_char, c_void};

use common::Value;

use crate::memory::Heap;

/// `ffi_take_c_string(ptr, free) -> string`: the C string at `ptr` as a new
/// string, then `ptr` freed with the C function at address `free` (libc
/// `free` when `0`). A null `ptr` comes back as the null word a `string`
/// result has without `#[owned]`, and nothing is freed.
pub fn host_take_c_string(heap: &mut Heap, args: &[Value]) -> Value {
    let ptr = args.first().map_or(0, Value::as_int) as usize;
    let free = args.get(1).map_or(0, Value::as_int) as usize;
    if ptr == 0 {
        return Value::from(0u64);
    }
    // SAFETY: the extern's declaration says C returned a NUL-terminated
    // string the caller owns.
    let text = unsafe { CStr::from_ptr(ptr as *const c_char) }
        .to_string_lossy()
        .into_owned();
    let s = heap.alloc_string(text);
    if free == 0 {
        // SAFETY: `#[owned]` without `free =` says `malloc` made it.
        unsafe { libc::free(ptr as *mut c_void) };
    } else {
        // SAFETY: `free` is the address of the block's `fn name(ptr p);`.
        let f: extern "C" fn(*mut c_void) =
            unsafe { std::mem::transmute::<usize, extern "C" fn(*mut c_void)>(free) };
        f(ptr as *mut c_void);
    }
    Value::from(s.as_ptr() as *mut u8 as u64)
}

/// HostInvoke wiring, after the float bits.
pub const C_STRINGS_WIRING: &[(&str, usize, crate::HostValueFn)] =
    &[(common::FFI_TAKE_C_STRING_NATIVE, 2, host_take_c_string)];

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static FREED: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn counting_free(p: *mut c_void) {
        FREED.fetch_add(1, Ordering::SeqCst);
        unsafe { libc::free(p) };
    }

    fn c_string(s: &str) -> usize {
        let p = unsafe { libc::malloc(s.len() + 1) } as *mut u8;
        unsafe {
            std::ptr::copy_nonoverlapping(s.as_ptr(), p, s.len());
            *p.add(s.len()) = 0;
        }
        p as usize
    }

    #[test]
    fn copies_then_frees_with_the_given_function() {
        let mut heap = Heap::default();
        let free = counting_free as extern "C" fn(*mut c_void) as usize;
        let before = FREED.load(Ordering::SeqCst);
        let v = host_take_c_string(
            &mut heap,
            &[
                Value::from(c_string("owned") as i64),
                Value::from(free as i64),
            ],
        );
        assert_ne!(v.as_int(), 0);
        assert_eq!(FREED.load(Ordering::SeqCst), before + 1);
        // libc `free` when no function is given; null frees nothing.
        let v = host_take_c_string(
            &mut heap,
            &[Value::from(c_string("plain") as i64), Value::from(0i64)],
        );
        assert_ne!(v.as_int(), 0);
        let v = host_take_c_string(&mut heap, &[Value::from(0i64), Value::from(free as i64)]);
        assert_eq!(v.as_int(), 0);
        assert_eq!(FREED.load(Ordering::SeqCst), before + 1);
    }
}

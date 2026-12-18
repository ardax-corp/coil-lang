//! C function pointers for C → coil callbacks made by the runtime's calls:
//! a thunk the native engine compiles per callback (native code's direct
//! calls have thunks of their own, compiled with the program).

use std::ffi::c_void;

use super::signature::FfiError;

/// A callback's C function pointer: a thunk the native engine made, which
/// lives as long as the process.
pub struct OwnedClosure(*const c_void);

impl OwnedClosure {
    pub fn code_ptr_usize(&self) -> usize {
        self.0 as usize
    }
}

/// Type-erased reentrant call into the running program: the body at the
/// offset, with the callback signature (a `tag::CALLBACK` aux, see
/// [`common::decode_callback_sig`]), on the C arguments as raw words (an
/// `int` or `ptr` as its bits, a `double`'s bits, a `bool` as 0 or 1, a C
/// string's pointer). Its result word is the C result the same way.
pub type ProgramCallFn = unsafe fn(*mut c_void, u32, u32, *const u64, usize) -> u64;

/// A C function pointer that calls the coil function at `fn_offset` with
/// callback signature `aux` through `call_fn`.
pub fn make_callback(
    program: *mut c_void,
    fn_offset: u32,
    aux: u32,
    call_fn: ProgramCallFn,
) -> Result<OwnedClosure, FfiError> {
    super::stub::callback_thunk(program, fn_offset, aux, call_fn).map(OwnedClosure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::tag;
    use std::ffi::c_void;

    unsafe fn fake_call(
        _program: *mut c_void,
        _offset: u32,
        aux: u32,
        words: *const u64,
        len: usize,
    ) -> u64 {
        let words = unsafe { std::slice::from_raw_parts(words, len) };
        match common::decode_callback_sig(aux).unwrap() {
            (_, tag::FLOAT) => (f64::from_bits(words[0]) * 1.5 + words[1] as f64).to_bits(),
            (_, tag::BOOL) => u64::from(words[0] == 1),
            _ => words.iter().sum::<u64>() * 2,
        }
    }

    #[test]
    fn a_callback_takes_and_returns_its_signature_s_types() {
        let closure = make_callback(std::ptr::null_mut(), 0, 0, fake_call).expect("closure");
        let cb: unsafe extern "C" fn(i64) -> i64 =
            unsafe { std::mem::transmute(closure.code_ptr_usize()) };
        assert_eq!(unsafe { cb(21) }, 42);

        let aux = common::encode_callback_sig(&[tag::FLOAT, tag::INT], tag::FLOAT).unwrap();
        let closure = make_callback(std::ptr::null_mut(), 0, aux, fake_call).expect("closure");
        let cb: unsafe extern "C" fn(f64, i64) -> f64 =
            unsafe { std::mem::transmute(closure.code_ptr_usize()) };
        assert_eq!(unsafe { cb(2.0, 4) }, 7.0);

        let aux = common::encode_callback_sig(&[tag::BOOL], tag::BOOL).unwrap();
        let closure = make_callback(std::ptr::null_mut(), 0, aux, fake_call).expect("closure");
        let cb: unsafe extern "C" fn(bool) -> bool =
            unsafe { std::mem::transmute(closure.code_ptr_usize()) };
        assert!(unsafe { cb(true) });
        assert!(!unsafe { cb(false) });
    }
}

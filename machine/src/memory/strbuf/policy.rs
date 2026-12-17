//! Folded string_classes.coil rows and linked string_storage.coil plans, including on WASI.
//! Invalid plans fail closed. No host renderer or policy lookup is needed.
use super::INLINE_MAX;

include!(concat!(env!("OUT_DIR"), "/string_classes.rs"));
const _: () = assert!(INLINE <= INLINE_MAX);

unsafe extern "C" {
    fn coil_bootstrap_rc_string_growth(ctx: *const u64, len: u64, maximum: u64) -> u64;
    fn coil_bootstrap_rc_string_retention(ctx: *const u64, view: u64, capacity: u64) -> u64;
}

#[repr(u64)]
#[derive(Clone, Copy, Debug)]
pub(super) enum Source {
    Copy,
    Decode,
    Slice,
    SharedSlice,
    Join,
    SharedJoin,
}

#[derive(Debug, PartialEq)]
pub(super) enum Storage {
    Inline,
    Owned,
    Share,
    View,
    Claim,
    Grow(usize),
}

#[derive(Debug, PartialEq)]
pub(crate) enum Retention {
    Keep,
    Replace,
    Copy,
}

#[cold]
fn invalid() -> ! {
    panic!("invalid Coil string backing plan")
}

#[inline(always)]
pub(super) fn storage(len: usize, source: Source) -> Storage {
    let class = if len <= INLINE {
        0
    } else if len < SLICEABLE {
        1
    } else if u32::try_from(len).is_ok() {
        2
    } else {
        3
    };
    let mut action = u64::from(ROWS[class][source as usize]);
    if action == 5 {
        // SAFETY: private scalar bootstrap function, no context or memory access.
        action = unsafe {
            coil_bootstrap_rc_string_growth(std::ptr::null(), len as u64, u64::from(u32::MAX))
        };
    }
    #[cfg(feature = "string-audit")]
    eprintln!("str-policy storage {source:?} {action}");
    match action {
        0 if len <= INLINE_MAX => Storage::Inline,
        1 => Storage::Owned,
        2 if u32::try_from(len).is_ok() => Storage::Share,
        3 if matches!(source, Source::SharedSlice) => Storage::View,
        4 if matches!(source, Source::SharedJoin) && u32::try_from(len).is_ok() => Storage::Claim,
        n if matches!(source, Source::Join)
            && n >= len as u64
            && n > 4
            && u32::try_from(n).is_ok() =>
        {
            Storage::Grow(n as usize)
        }
        _ => invalid(),
    }
}

#[inline]
pub(super) fn retain(len: u32, cap: usize, exclusive: bool) -> Retention {
    let facts = (u64::from(len) << 1) | u64::from(exclusive);
    // SAFETY: the planner reads only the two scalar arguments.
    let action = unsafe { coil_bootstrap_rc_string_retention(std::ptr::null(), facts, cap as u64) };
    #[cfg(feature = "string-audit")]
    eprintln!("str-policy retain {action}");
    match action {
        0 => Retention::Keep,
        1 if exclusive => Retention::Replace,
        2 => Retention::Copy,
        _ => invalid(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backing_boundaries() {
        use Source::*;
        assert_eq!(storage(INLINE_MAX, Copy), Storage::Inline);
        assert_eq!(storage(INLINE_MAX + 1, Copy), Storage::Owned);
        assert_eq!(
            storage(super::super::SLICEABLE_MIN - 1, Decode),
            Storage::Owned
        );
        assert_eq!(storage(super::super::SLICEABLE_MIN, Decode), Storage::Share);
        assert_eq!(storage(31, SharedSlice), Storage::View);
        assert_eq!(storage(31, Slice), Storage::Share);
        assert_eq!(storage(31, SharedJoin), Storage::Claim);
        assert_eq!(storage(31, Join), Storage::Grow(62));
        assert_eq!(storage(1 << 31, Join), Storage::Owned);
        assert_eq!(retain(512, 4096, true), Retention::Keep);
        assert_eq!(retain(511, 4096, true), Retention::Replace);
        assert_eq!(retain(511, 4096, false), Retention::Copy);
        assert_eq!(retain(u32::MAX, u32::MAX as usize, false), Retention::Keep);
    }
}

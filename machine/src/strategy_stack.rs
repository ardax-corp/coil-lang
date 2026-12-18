//! Stack mappings outlive heap contexts (a suspended generator can be
//! finalized after its driver). Keep the code that owns the mapping with it.
use crate::native::NativeCode;
#[cfg(windows)]
use crate::os_pages::os;
use crate::os_pages::{page_size, stack_pages as pages};
use corosensei::stack::{DefaultStack, Stack, StackPointer, valgrind::ValgrindStackRegistration};
use std::sync::Arc;

type Pages = unsafe extern "C" fn(u64, u64, u64, u64) -> u64;
pub(crate) type StackFn = unsafe extern "C" fn(Pages, usize, usize) -> usize;
#[derive(Clone, Copy)]
pub(crate) enum StackHook {
    Native(StackFn),
    Interpreted(crate::native::InterpretHook, usize),
}

impl StackHook {
    // SAFETY: the owning NativeCode must cover the call. Release receives
    // exactly the mapping and usable size supplied at allocation.
    unsafe fn call(self, a: usize, b: usize) -> usize {
        unsafe {
            match self {
                Self::Native(f) => f(pages, a, b),
                // Stack MIR calls stack_pages directly, with no heap context.
                Self::Interpreted(run, body) => {
                    run(body, std::ptr::null(), a as u64, b as u64) as usize
                }
            }
        }
    }
}

pub(crate) type StackHooks = (StackHook, StackHook);

pub(crate) enum FiberStack {
    // A runtime without program stack hooks.
    System(DefaultStack),
    Strategy {
        _registration: ValgrindStackRegistration,
        mapping: Mapping,
    },
}

pub(crate) struct Mapping {
    limit: StackPointer,
    base: StackPointer,
    size: usize,
    _code: Arc<NativeCode>,
    free: StackHook,
    #[cfg(windows)]
    teb: corosensei::stack::StackTebFields,
}

impl FiberStack {
    pub(crate) fn new(code: &Arc<NativeCode>, size: usize) -> Option<Self> {
        let Some((stack, free)) = code.stack_hooks else {
            return DefaultStack::new(size).ok().map(Self::System);
        };
        let page = page_size();
        let size = size
            .max(corosensei::stack::MIN_STACK_SIZE)
            .checked_next_multiple_of(page)?;
        #[cfg(windows)]
        let size = size.checked_add(os::growth_pages())?;
        let len = size.checked_add(page)?;
        // SAFETY: the built-in strategy takes a page-rounded size and
        // returns a guarded mapping of len bytes or zero on failure.
        let limit = StackPointer::new(unsafe { stack.call(size, 0) })?;
        let base = StackPointer::new(limit.get() + len).unwrap();
        let mapping = Mapping {
            limit,
            base,
            size,
            _code: code.clone(),
            free,
            #[cfg(windows)]
            teb: corosensei::stack::StackTebFields {
                StackBase: base.get(),
                StackLimit: base.get() - page,
                DeallocationStack: limit.get(),
                GuaranteedStackBytes: os::guarantee(),
            },
        };
        Some(Self::Strategy {
            _registration: ValgrindStackRegistration::new(limit.get() as *mut u8, len),
            mapping,
        })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: corosensei has finished with the stack. Its program
        // still owns the code and only this mapping owns the reservation.
        unsafe { self.free.call(self.limit.get(), self.size) };
    }
}

// SAFETY: both variants own page-aligned downward-growing stacks with a
// hard guard at limit and at least MIN_STACK_SIZE usable bytes above it.
unsafe impl Stack for FiberStack {
    fn base(&self) -> StackPointer {
        match self {
            Self::System(s) => s.base(),
            Self::Strategy { mapping: m, .. } => m.base,
        }
    }

    fn limit(&self) -> StackPointer {
        match self {
            Self::System(s) => s.limit(),
            Self::Strategy { mapping: m, .. } => m.limit,
        }
    }

    #[cfg(windows)]
    fn teb_fields(&self) -> corosensei::stack::StackTebFields {
        match self {
            Self::System(s) => s.teb_fields(),
            Self::Strategy { mapping: m, .. } => m.teb,
        }
    }

    #[cfg(windows)]
    fn update_teb_fields(&mut self, limit: usize, guarantee: usize) {
        match self {
            Self::System(s) => s.update_teb_fields(limit, guarantee),
            Self::Strategy { mapping: m, .. } => {
                m.teb.StackLimit = limit;
                m.teb.GuaranteedStackBytes = guarantee;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static FREED: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn allocate(pages: Pages, size: usize, _: usize) -> usize {
        let page = page_size() as u64;
        // SAFETY: protect the first page of the mapping just obtained.
        unsafe {
            let ptr = pages(common::MEM_OS_MAP_ID.into(), size as u64 + page, 0, 0);
            if ptr != 0 && pages(common::MEM_OS_PROTECT_ID.into(), ptr, page, 0) == 0 {
                pages(common::MEM_OS_UNMAP_ID.into(), ptr, size as u64 + page, 0);
                return 0;
            }
            ptr as usize
        }
    }

    unsafe extern "C" fn free(pages: Pages, ptr: usize, size: usize) -> usize {
        // SAFETY: the unique reservation returned by allocate.
        unsafe {
            pages(
                common::MEM_OS_UNMAP_ID.into(),
                ptr as u64,
                (size + page_size()) as u64,
                0,
            )
        };
        FREED.store(ptr, Ordering::SeqCst);
        0
    }

    #[test]
    fn stack_keeps_its_program_through_reuse_and_releases_it_on_drop() {
        let mut code = NativeCode::new(vec![], vec![]);
        code.stack_hooks = Some((StackHook::Native(allocate), StackHook::Native(free)));
        let code = Arc::new(code);
        let owner = Arc::downgrade(&code);
        let mut stack = FiberStack::new(&code, 1024 * 1024 + 1).unwrap();
        drop(code);
        let low = stack.limit().get();
        let high = stack.base().get();
        assert!(high - low >= 1024 * 1024 + 1 + page_size());
        for _ in 0..2 {
            let addr = corosensei::on_stack(&mut stack, || {
                let local = 1u8;
                std::ptr::from_ref(&local) as usize
            });
            assert!((low + page_size()..high).contains(&addr));
            assert!(owner.upgrade().is_some());
            assert_eq!(FREED.load(Ordering::SeqCst), 0);
        }
        drop(stack);
        assert_eq!(FREED.load(Ordering::SeqCst), low);
        assert!(owner.upgrade().is_none());
    }
}

//! The restricted MIR used by embedded heap operations. The driver and
//! its allocation safepoints cannot be re-entered while allocating a slot.
//! Keep the value file and parallel phi moves on the caller's stack.

use crate::{exec, reg};
use compiler::native_mir::{MirConst, MirFunc, MirInst, MirUnaryOp, Terminator};
use std::sync::atomic::{AtomicU64, Ordering};

const WORDS: usize = 512;

impl crate::InterpProgram {
    /// Bind the reserved memory operations of a compiler-produced program.
    /// The program owns the bodies for as long as a heap uses their entries.
    ///
    /// # Safety
    /// The embedded strategies must be compiler-owned, with the names
    /// and ABI reserved for these modules.
    pub unsafe fn into_code(self, complete: bool) -> machine::native::NativeCode {
        let code =
            machine::native::NativeCode::new(self.entries, self.sites).with_complete(complete);
        let resolve = |name: &str| {
            let body = self.keep.bodies.iter().find(|b| b.mir.name == name)?;
            if body.mir.types.len() > WORDS || body.refused {
                return None;
            }
            Some(std::ptr::from_ref(&body.mir) as usize)
        };
        // SAFETY: the compiler reserves the embedded module names. No
        // arbitrary program function can stand in for these bodies.
        let code = unsafe { code.with_interpreted_strategy(run, resolve) };
        code.with_keep(self.keep)
    }
}

/// Caller holds the program alive. Arguments and memory accesses have
/// exactly the same preconditions as the native lowering of this hook.
unsafe fn run(body: usize, ctx: *const u64, a: u64, b: u64) -> u64 {
    let f = unsafe { &*(body as *const MirFunc) };
    let mut regs = [0u64; WORDS];
    let mut moves = [0u64; WORDS];
    for (&param, value) in f.params.iter().zip([a, b, 0, u64::MAX]) {
        regs[reg(param)] = value;
    }
    let atomic = matches!(f.name.as_str(), "mem_slab::chunk_of" | "mem_slab::publish");
    let mut block = f.entry;
    let mut prev = block;
    loop {
        let bb = f.block(block);
        let mut count = 0;
        for inst in &bb.insts {
            if let MirInst::Phi { args, .. } = inst {
                let (_, src) = args
                    .iter()
                    .find(|(from, _)| *from == prev)
                    .expect("phi edge");
                moves[count] = regs[reg(*src)];
                count += 1;
            }
        }
        let mut incoming = moves[..count].iter();
        for inst in &bb.insts {
            let v = |id| regs[reg(id)];
            let (dest, word) = match inst {
                MirInst::Probe { .. } => continue,
                MirInst::Phi { dest, .. } => (dest, *incoming.next().expect("phi move")),
                MirInst::Const {
                    dest,
                    c: MirConst::I64(k),
                } => (dest, *k as u64),
                MirInst::Const {
                    dest,
                    c: MirConst::Bool(k),
                } => (dest, *k as u64),
                MirInst::Bin {
                    dest, op, lhs, rhs, ..
                } => (
                    dest,
                    exec::ibin(*op, v(*lhs) as i64, v(*rhs) as i64).expect("hook integer operation")
                        as u64,
                ),
                MirInst::Cmp {
                    dest, op, lhs, rhs, ..
                } => (dest, exec::icmp(*op, v(*lhs) as i64, v(*rhs) as i64) as u64),
                MirInst::Unary {
                    dest,
                    op: MirUnaryOp::Not,
                    src,
                } => (dest, v(*src) ^ 1),
                MirInst::Unary {
                    dest,
                    op: MirUnaryOp::Neg,
                    src,
                } => (dest, v(*src).wrapping_neg()),
                MirInst::HostInvoke {
                    dest,
                    native_id,
                    args,
                    ..
                } => {
                    let mut words = [0; 3];
                    for (dst, &id) in words.iter_mut().zip(args) {
                        *dst = v(id);
                    }
                    // SAFETY: the embedded hooks use the same raw memory
                    // operations and layouts as their native counterparts.
                    (dest, unsafe { host(ctx, *native_id, words, atomic) })
                }
                other => panic!("unexpected instruction in {}: {other:?}", f.name),
            };
            regs[reg(*dest)] = word;
        }
        prev = block;
        block = match bb.term.as_ref().expect("hook terminator") {
            Terminator::Jump { dest } => *dest,
            Terminator::Br {
                cond,
                taken,
                not_taken,
            } => {
                if regs[reg(*cond)] == 0 {
                    *not_taken
                } else {
                    *taken
                }
            }
            Terminator::Return { lo, .. } => return lo.map_or(0, |id| regs[reg(id)]),
            other => panic!("unexpected terminator in {}: {other:?}", f.name),
        };
    }
}

unsafe fn host(ctx: *const u64, id: u16, [a, b, c]: [u64; 3], atomic: bool) -> u64 {
    use machine::native::{STRATEGY_BUMPS, STRATEGY_COUNTS};
    // SAFETY: these are the compiler's embedded memory hooks. A page
    // service context contains the provider followed by its stock entry.
    unsafe {
        match id {
            common::MEM_COUNTERS_ID => *ctx.add(STRATEGY_COUNTS),
            common::MEM_BUMPS_ID => *ctx.add(STRATEGY_BUMPS),
            common::MEM_LAYOUT_ID => machine::layout_value(a as i64) as u64,
            common::NUM_WRAPPING_ADD_ID => a.wrapping_add(b),
            common::NUM_WRAPPING_SUB_ID => a.wrapping_sub(b),
            common::NUM_WRAPPING_MUL_ID => a.wrapping_mul(b),
            common::MEM_LOAD8_ID => (a as *const u8).read() as u64,
            common::MEM_LOAD32_ID => (a as *const u32).read_unaligned() as u64,
            common::MEM_LOAD64_ID if atomic => {
                AtomicU64::from_ptr(a as *mut u64).load(Ordering::Acquire)
            }
            common::MEM_LOAD64_ID => (a as *const u64).read_unaligned(),
            common::MEM_STORE8_ID => {
                (a as *mut u8).write(b as u8);
                0
            }
            common::MEM_STORE64_ID => {
                (a as *mut u64).write_unaligned(b);
                0
            }
            common::MEM_CAS64_ID => AtomicU64::from_ptr(a as *mut u64)
                .compare_exchange(b, c, Ordering::SeqCst, Ordering::SeqCst)
                .unwrap_or_else(|old| old),
            common::MEM_COPY_ID | common::MEM_HOST_AVAILABLE_ID..=common::MEM_HOST_FREE_ID | common::MEM_OS_MAP_ID | common::MEM_OS_UNMAP_ID | common::MEM_OS_RELEASE_ID => {
                let provider = std::mem::transmute::<usize, unsafe extern "C" fn(u64, u64, u64, u64) -> u64>(*ctx as usize);
                let arg = if matches!(id, common::MEM_COPY_ID | common::MEM_HOST_RESIZE_ID) { c } else { *ctx.add(1) };
                provider(u64::from(id), a, b, arg)
            }
            _ => panic!("unexpected slab primitive {id}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use machine::{Heap, ObjInstance, Object};

    #[test]
    fn embedded_slab_without_native_code() {
        let bodies = compiler::native_mir::without_native_capture(|| {
            compiler::native_mir::start_native_capture();
            let result = compiler::Pipeline::new().compile_src("fn main() {}");
            let bodies = compiler::native_mir::take_native_capture();
            result.map(|_| bodies)
        })
        .unwrap_or_else(|e| panic!("compiler failed: {e:?}"));
        let program = crate::prepare(bodies, &Default::default());
        for name in common::SLAB_HOOKS {
            assert!(
                program
                    .keep
                    .bodies
                    .iter()
                    .any(|b| b.mir.name == name && b.mir.types.len() <= super::WORDS && !b.refused),
                "{name}"
            );
        }
        // A rooted chain ending in a self-cycle. Its tail is live even
        // when only the head has an uncounted runtime root.
        let pass = program.keep.bodies.iter()
            .find(|b| b.mir.name == "mem_slab::cycle_pass").unwrap();
        let body = std::ptr::from_ref(&pass.mir) as usize;
        let mut rows = [[0u64, 0, 1, 1], [1, 1, 2, 0], [2, 2, 3, 0], [1, 3, 4, 0]];
        let edges = [1u64, 2, 2, 3];
        let mut queue = [0u64; 4];
        let graph = [rows.as_mut_ptr() as u64, edges.as_ptr() as u64, queue.as_mut_ptr() as u64];
        // SAFETY: all indices are in range and the queue holds all rows.
        let live = unsafe { super::run(body, std::ptr::null(), graph.as_ptr() as u64, 4) };
        assert_eq!(live, 3);
        assert_eq!(rows.map(|row| row[3]), [1, 1, 1, 0]);
        assert_eq!(rows.map(|row| row[0]), [0, 0, 0, 0]);

        // SAFETY: the empty program carries only compiler-defined hooks.
        let code = std::sync::Arc::new(unsafe { program.into_code(true) });
        for nursery in [false, true] {
            let mut heap = Heap::default();
            heap.set_strategy(&code);
            heap.set_nursery(nursery);
            let id = heap.publish_for_threads();
            let mut seen = Vec::new();
            for _ in 0..2500 {
                let (obj, _) =
                    heap.alloc(ObjInstance::with_type_id_and_fields(5, 1), Object::Instance);
                seen.push(obj.addr());
            }
            assert!(heap.slab_chunk_count() > 1);
            for addr in seen {
                assert!(heap.contains_addr(addr));
                assert_eq!(machine::published_owner(addr), Some(id));
            }
        }
    }
}

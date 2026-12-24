//! The restricted MIR used by embedded heap operations. The driver and
//! its allocation safepoints cannot be re-entered while allocating a slot.
//! Keep the value file and parallel phi moves on the caller's stack.

use crate::{exec, reg};
use compiler::native_mir::{MirConst, MirFunc, MirInst, MirUnaryOp, Terminator};
use machine::native::bootstrap::primitive;

// Only the largest simultaneous phi move needs storage beside the
// register file. Keep the same total 8 KiB budget for both.
const WORDS: usize = 1024;

fn fits(f: &MirFunc) -> bool {
    let Some(spare) = WORDS.checked_sub(f.types.len()) else { return false };
    f.blocks.iter().all(|block| {
        block.insts.iter().filter(|i| matches!(i, MirInst::Phi { .. })).count() <= spare
    })
}

impl crate::InterpProgram {
    /// Bind the reserved memory operations of a compiler-produced program.
    /// The program owns the bodies for as long as a heap uses their entries.
    ///
    /// # Safety
    /// Reserved entries must come from the compiler, including validated
    /// overrides from trusted memory modules. Any attached native strategy
    /// must cover the program's hooks and outlive the resulting code.
    pub unsafe fn into_code(self, complete: bool) -> machine::native::NativeCode {
        // Native MIR and the debugger attach JIT entries. WASI (including
        // mixed code) and compile-time execution use the same bodies here.
        let native = self.entries.iter().any(|e| e.pc == machine::native::STRATEGY_ALLOC_PC);
        let code =
            machine::native::NativeCode::new(self.entries, self.sites).with_complete(complete);
        // SAFETY: the dispatcher owns every body and has no compiled
        // alternative. A missing publication blocks the whole collection.
        let code = if self.keep.bodies.iter().all(|b| b.native.is_none() && b.ops.is_none()) {
            unsafe { code.with_mir_parks(exec::entry) }
        } else {
            code
        };
        if native {
            return code.with_keep(self.keep);
        }
        let resolve = |name: &str| {
            let body = self.keep.bodies.iter().find(|b| b.mir.name == name)?;
            if !fits(&body.mir) || body.refused {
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
    let mut scratch = [0u64; WORDS];
    let (regs, moves) = scratch.split_at_mut(f.types.len());
    for (&param, value) in f.params.iter().zip([a, b, 0, u64::MAX]) {
        regs[reg(param)] = value;
    }
    #[cfg(not(target_family = "wasm"))]
    let stack = compiler::macros::STACK_HOOKS.contains(&f.name.as_str());
    let atomic = matches!(f.name.as_str(), "mem::slab::chunk_of" | "mem::slab::publish" | "mem::slab::unlink_chunk");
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
                MirInst::Select { dest, cond, then, els, .. } => (dest, if v(*cond) != 0 { v(*then) } else { v(*els) }),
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
                    // Stack pages need OS protection, never the slab or
                    // host chunk provider. Their mapping can outlive a heap.
                    #[cfg(not(target_family = "wasm"))]
                    if stack && (common::MEM_OS_MAP_ID..=common::MEM_OS_PAGE_SIZE_ID).contains(native_id) {
                        // SAFETY: same guard and mapping contract as native stack hooks.
                        regs[reg(*dest)] = unsafe { machine::native::stack_page(*native_id, words) };
                        continue;
                    }
                    // SAFETY: the embedded hooks use the same raw memory
                    // operations and layouts as their native counterparts.
                    (dest, unsafe { primitive(ctx, *native_id, words, atomic) })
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
                    .any(|b| b.mir.name == name && super::fits(&b.mir) && !b.refused),
                "{name}"
            );
        }
        // Run the large slot walker on the interpreter itself. A bare
        // heap could otherwise hide an unbound hook behind bootstrap.
        let slots = program.keep.bodies.iter()
            .find(|b| b.mir.name == "mem::slab::owned_slots").unwrap();
        let body = std::ptr::from_ref(&slots.mir) as usize;
        let mut out = [0u64; 64];
        let span = [0u64, 3, 0, (1 << 63) | 4, 0, 0, out.as_mut_ptr() as u64];
        // SAFETY: frame mode reads the mask only. Output fits all homes.
        let n = unsafe { super::run(body, std::ptr::null(), span.as_ptr() as u64, 64) };
        assert_eq!(&out[..n as usize], &[4, 126]);

        // A leaf discovered last need not own the last edge. Count
        // repeated edges and overwrite all scratch, including zeroes.
        let incoming = program.keep.bodies.iter()
            .find(|b| b.mir.name == "mem::slab::cycle_incoming").unwrap();
        let body = std::ptr::from_ref(&incoming.mir) as usize;
        let edges = [2u64, 2, 3, 0, 0];
        let mut counts = [u64::MAX; 4];
        let span = [edges.as_ptr() as u64, edges.len() as u64, counts.as_mut_ptr() as u64];
        // SAFETY: all five destinations are in 0..4.
        let n = unsafe { super::run(body, std::ptr::null(), span.as_ptr() as u64, 4) };
        assert_eq!(n, 4);
        assert_eq!(counts, [2, 0, 2, 1]);

        // A rooted chain ending in a self-cycle. Its tail is live even
        // when only the head has an uncounted runtime root.
        let pass = program.keep.bodies.iter()
            .find(|b| b.mir.name == "mem::slab::cycle_pass").unwrap();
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

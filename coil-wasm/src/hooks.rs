//! The hooks of a program's own memory strategy
//! (`docs/internals/memory-in-coil.md`), as bodies of the runtime: rt.coil
//! calls each by a C name (`coil_strategy_<hook>`) with three words, the
//! first what the hook's memory natives go through.
use common::{SLAB_HOOKS, SLAB_SYMBOLS};
use compiler::macros::{MEM_ARENA_HOOKS, MEM_GC_HOOKS, MEM_RC_HOOKS, STACK_HOOKS};
use compiler::native_mir::{MirConst, MirExternSig, MirFunc, MirInst, MirTy, NativeBody, ValueId};

/// What the runtime calls `symbol`, a hook's, when the program has it.
pub fn body_of(symbol: &str) -> Option<String> {
    symbol.strip_prefix("coil_strategy_").map(|h| format!("coil_rt::hook_{h}"))
}

/// The strategy's hooks in `program` that the runtime calls.
pub fn bodies(program: &[NativeBody]) -> Vec<NativeBody> {
    let find = |name: &str| program.iter().find(|b| b.name == name);
    let alloc = [MEM_GC_HOOKS, MEM_ARENA_HOOKS, MEM_RC_HOOKS].iter().find_map(|h| find(h[2]));
    let own = alloc.map(|b| ("coil_strategy_alloc", b)).into_iter();
    let stacks = ["coil_strategy_stack", "coil_strategy_free_stack"].into_iter().zip(STACK_HOOKS);
    let slab = SLAB_SYMBOLS.into_iter().zip(SLAB_HOOKS).filter(|(_, h)| find(h).is_some_and(|b| b.mir.params.len() == 2));
    own.chain(stacks.chain(slab).filter_map(|(s, h)| Some((s, find(h)?))))
        .filter_map(|(symbol, b)| Some(NativeBody { name: body_of(symbol)?, entry: None, mir: entry_of(&b.name, &b.mir) }))
        .collect()
}

/// Values and ops added to a hook.
struct Added {
    types: Vec<MirTy>,
    ops: Vec<MirInst>,
}

impl Added {
    fn value(&mut self) -> ValueId {
        self.types.push(MirTy::I64);
        ValueId(self.types.len() as u32 - 1)
    }

    fn word(&mut self, k: i64) -> ValueId {
        let dest = self.value();
        self.ops.push(MirInst::Const { dest, c: MirConst::I64(k) });
        dest
    }

    fn native(&mut self, id: u16, args: Vec<ValueId>) -> ValueId {
        let dest = self.value();
        self.ops.push(MirInst::HostInvoke { dest, dest_hi: None, native_id: id, layout: 0, args });
        dest
    }

    /// Memory native `id` of `args`, which a hook asks its provider for
    /// (`coil_rt::st_service`): the context itself for a stack's hook,
    /// which can outlive the heap, else its first word, whose second goes
    /// along.
    fn provided(&mut self, context: ValueId, slab: bool, dest: ValueId, id: u16, args: &[ValueId]) {
        let zero = self.word(0);
        let mut words = [self.word(i64::from(id)), zero, zero, zero];
        words[1..][..args.len()].copy_from_slice(args);
        let mut provider = context;
        if slab {
            if id != common::MEM_COPY_ID && id != common::MEM_HOST_RESIZE_ID {
                let eight = self.word(8);
                let at = self.native(common::NUM_WRAPPING_ADD_ID, vec![context, eight]);
                words[3] = self.native(common::MEM_LOAD64_ID, vec![at]);
            }
            provider = self.native(common::MEM_LOAD64_ID, vec![context]);
        }
        let int = common::tag::INT;
        let sig = MirExternSig { symbol: "coil_rt_call4".to_string(), params: vec![int; 5], ret: int, variadic: None, structs: Vec::new() };
        // The first three are any extern call's own (its handle's static).
        let args = [zero, zero, zero, provider].into_iter().chain(words).collect();
        self.ops.push(MirInst::ExternCall { dest, sig: Box::new(sig), args });
    }
}

/// Hook `f` as a function of the runtime's three words.
fn entry_of(name: &str, f: &MirFunc) -> MirFunc {
    let mut f = f.clone();
    let mut added = Added { types: std::mem::take(&mut f.types), ops: Vec::new() };
    let context = added.value();
    let given: Vec<ValueId> = std::mem::replace(&mut f.params, vec![context]);
    for k in 0..given.len().max(2) {
        match given.get(k) {
            Some(&p) if k < 2 => f.params.push(p),
            // The `alloc` hook also takes the object's size and type, which
            // the runtime counted and checked before the call.
            Some(&dest) => added.ops.push(MirInst::Const { dest, c: MirConst::I64(if k == 2 { 0 } else { -1 }) }),
            None => f.params.push(added.value()),
        }
    }
    let slab = SLAB_HOOKS.contains(&name);
    let asks = slab || STACK_HOOKS.contains(&name);
    f.blocks.sort_by_key(|b| b.id != f.entry);
    for b in &mut f.blocks {
        for i in std::mem::take(&mut b.insts) {
            match i {
                MirInst::HostInvoke { dest, dest_hi: None, native_id, args, .. } if asks && through_provider(native_id) => added.provided(context, slab, dest, native_id, &args),
                i => added.ops.push(i),
            }
        }
        b.insts = std::mem::take(&mut added.ops);
    }
    f.types = added.types;
    f
}

/// Whether a hook asks its provider for memory native `id`.
fn through_provider(id: u16) -> bool {
    id == common::MEM_COPY_ID || (common::MEM_HOST_AVAILABLE_ID..=common::MEM_HOST_FREE_ID).contains(&id) || (common::MEM_OS_MAP_ID..=common::MEM_OS_PAGE_SIZE_ID).contains(&id)
}

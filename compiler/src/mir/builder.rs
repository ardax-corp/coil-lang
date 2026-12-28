//! Braun-style SSA builder for the numeric subset.
//!
//! Locals are frame slots. Sealing a block completes incomplete φs. This is
//! construction only.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use common::DebugLoc;

use super::func::{MirBlock, MirFunc, ValueClass};
use super::inst::{
    BlockId, LocalId, MirBinOp, MirCastKind, MirCmpOp, MirConst, MirInst, MirLaneShape, MirUnaryOp,
    Terminator, ValueId,
};
use super::ty::MirTy;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirError {
    Msg(String),
}

impl std::fmt::Display for MirError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Msg(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for MirError {}

impl MirError {
    fn msg(s: impl Into<String>) -> Self {
        Self::Msg(s.into())
    }
}

/// Incremental SSA constructor.
pub struct MirBuilder {
    func: MirFunc,
    current: Option<BlockId>,
    current_def: Vec<HashMap<LocalId, ValueId>>,
    sealed: Vec<bool>,
    preds: Vec<Vec<BlockId>>,
    incomplete_phis: Vec<Vec<(LocalId, ValueId)>>,
    /// The φs `read_variable` placed, as opposed to stack-join φs.
    var_phis: HashSet<ValueId>,
    subst: HashMap<ValueId, ValueId>,
    finished: bool,
    /// I6: type non-W4 HostInvoke as Value-word edges (barriers).
    pub allow_effects: bool,
    /// MIR lowering: type non-W4 HostInvoke as Value-word edges without the
    /// map-lift shortcuts `allow_effects` enables in lowering.
    pub allow_host_edges: bool,
    /// Loc of the IL op currently being lowered (C3 sparse DebugLoc).
    pub pending_loc: DebugLoc,
    /// Locals kept in a home ([`MirInst::HomeStore`]): each
    /// [`Self::def_local`] of one also writes its home.
    pub homed: HashMap<LocalId, u16>,
    /// The heap words [`Self::def_local`] bound ([`MirFunc::bound_words`]),
    /// with their locals.
    bound: Vec<(LocalId, ValueId)>,
    /// The other words [`Self::def_local`] bound, with their locals.
    unbound: Vec<(LocalId, ValueId)>,
    /// The local each of [`Self::var_phis`] merges.
    phi_locals: Vec<(LocalId, ValueId)>,
    /// Bumped by every [`Self::def_local`]: the write a read sees.
    def_count: u32,
    /// Each local's last [`Self::def_local`] number.
    def_gen: HashMap<LocalId, u32>,
    /// The local and write number each [`Self::use_local`] value was read
    /// from ([`Self::read_origin`]).
    origins: HashMap<ValueId, (LocalId, u32)>,
    /// Lowering an object an arena region makes (`HirFlags::REGION`): each
    /// `Alloc` goes in [`MirFunc::region_allocs`].
    pub region: bool,
    /// Lowering a call whose result a region may make (`HirFlags::REGION`
    /// on a call): its `Call` goes in [`MirFunc::region_calls`].
    pub region_call: bool,
}

impl MirBuilder {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            func: MirFunc::new(name),
            current: Some(BlockId(0)),
            current_def: vec![HashMap::default()],
            sealed: vec![false],
            preds: vec![Vec::new()],
            incomplete_phis: vec![Vec::new()],
            var_phis: HashSet::default(),
            subst: HashMap::default(),
            finished: false,
            allow_effects: false,
            region: false,
            region_call: false,
            allow_host_edges: false,
            pending_loc: DebugLoc::unknown(),
            homed: HashMap::default(),
            bound: Vec::new(),
            phi_locals: Vec::new(),
            unbound: Vec::new(),
            def_count: 0,
            def_gen: HashMap::default(),
            origins: HashMap::default(),
        }
    }

    pub fn func(&self) -> &MirFunc {
        &self.func
    }

    /// Let a call to `target` whose result the block returns be a
    /// `TailCall` ([`MirFunc::tail_targets`]).
    pub fn allow_tail_call(&mut self, target: crate::bodies::Label) {
        self.func.tail_targets.insert(target);
    }

    /// `dest` reads a field no store changes ([`MirFunc::invariant_loads`]).
    pub fn mark_invariant_load(&mut self, dest: ValueId) {
        self.func.invariant_loads.insert(dest);
    }

    /// Item `slot` of the tuple `object` (a dictionary, an existential
    /// pack): a `ProductLoad` no store changes, as tuples are immutable.
    pub fn ins_tuple_item(&mut self, object: ValueId, slot: u32, dest_ty: MirTy) -> Result<ValueId, MirError> {
        let dest = self.ins_product_load(object, slot, dest_ty)?;
        self.mark_invariant_load(dest);
        Ok(dest)
    }

    /// The code pointer in slot `slot` of the instance dictionary `dict`:
    /// an entry id, which no count is kept for.
    pub fn ins_dict_method(&mut self, dict: ValueId, slot: u32) -> Result<ValueId, MirError> {
        let callee = self.ins_tuple_item(dict, slot, MirTy::I64)?;
        self.mark_scalar_word(callee);
        Ok(callee)
    }

    /// `v` is a word of a ground number type ([`MirFunc::scalar_words`]).
    pub fn mark_scalar_word(&mut self, v: ValueId) {
        // A numeric match arm can read the very same SSA word that
        // carries a heap payload on another arm (e.g. a failed join).
        // value_ty erases MaybeObj for arithmetic, not for ownership.
        if self.func.ty(self.resolve(v)) != MirTy::MaybeObj {
            self.func.scalar_words.insert(v);
        }
    }

    /// Objects of type `type_id` are copied by value
    /// ([`MirFunc::value_objects`]).
    pub fn mark_value_object(&mut self, type_id: u32, class: ValueClass) {
        let c = self.func.value_objects.entry(type_id).or_default();
        c.packs |= class.packs;
        c.drops |= class.drops;
        c.borrows |= class.borrows;
    }

    /// `v` is a word of type `string` ([`MirFunc::string_words`]).
    pub fn mark_string_word(&mut self, v: ValueId) {
        self.func.string_words.insert(v);
    }

    /// `dest` is an `Index` read of a `byte` element
    /// ([`MirFunc::byte_loads`]).
    pub fn mark_byte_load(&mut self, dest: ValueId) {
        self.func.byte_loads.insert(dest);
    }

    /// `dest` is the result of a call to a pure function
    /// ([`MirFunc::pure_calls`]).
    pub fn mark_pure_call(&mut self, dest: ValueId) {
        self.func.pure_calls.insert(dest);
    }

    /// `dest` is the result of a call to a function that never resizes an
    /// array ([`MirFunc::steady_calls`]).
    pub fn mark_steady_call(&mut self, dest: ValueId) {
        self.func.steady_calls.insert(dest);
    }

    /// `dest`, an `i64` word, is the low word of a pair that may carry a
    /// heap payload (a call's result or a parameter): it becomes a
    /// [`MirTy::MaybeObj`]. A heap word stays what it is.
    pub fn mark_maybe_obj(&mut self, dest: ValueId) {
        let v = self.resolve(dest);
        if self.func.ty(v) == MirTy::I64 {
            self.func.types[v.index()] = MirTy::MaybeObj;
        }
    }

    pub fn entry(&self) -> BlockId {
        self.func.entry
    }

    pub fn set_ret_ty(&mut self, ty: MirTy) {
        self.func.ret_ty = Some(ty);
    }

    /// A two-word result's words, before any return: a body that never
    /// returns still has its callers' shape.
    pub fn set_ret_pair(&mut self, lo: MirTy, hi: MirTy) {
        self.func.ret_ty = Some(lo);
        self.func.ret_hi_ty = Some(hi);
        self.func.ret_layout = crate::layout::MirLayout::TwoSlot;
    }

    pub fn add_param(&mut self, ty: MirTy) -> Result<ValueId, MirError> {
        if !ty.is_specialized() {
            return Err(MirError::msg("param must be a specialized SSA type"));
        }
        let v = self.alloc(ty);
        self.func.params.push(v);
        Ok(v)
    }

    /// Bind a source local to an SSA value in the current block.
    pub fn def_local(&mut self, local: LocalId, val: ValueId) -> Result<(), MirError> {
        let home = self.homed.get(&local).copied();
        let b = self.cur()?;
        if self.func.ty(val).is_heap_word() {
            self.func.heap_slots.insert(local);
            self.bound.push((local, val));
        } else {
            self.func.word_slots.insert(local);
            self.unbound.push((local, val));
        }
        self.write_variable(local, b, val);
        self.def_count += 1;
        self.def_gen.insert(local, self.def_count);
        if let Some(home) = home {
            self.ins_home_store(home, val)?;
        }
        Ok(())
    }

    /// A new home of word type `ty`.
    pub fn add_home(&mut self, ty: MirTy) -> Result<u16, MirError> {
        let home = u16::try_from(self.func.homes.len()).map_err(|_| MirError::msg("too many homes"))?;
        self.func.homes.push(ty);
        Ok(home)
    }

    /// [`MirInst::HomeLoad`] of `home`, typed as the home.
    pub fn ins_home_load(&mut self, home: u16) -> Result<ValueId, MirError> {
        let ty = *self.func.homes.get(usize::from(home)).ok_or_else(|| MirError::msg("no such home"))?;
        let dest = self.alloc(ty);
        self.push(MirInst::HomeLoad { dest, home })?;
        Ok(dest)
    }

    /// [`MirInst::HomeStore`] of `value` to `home`. Dest is a `bool` unit token.
    pub fn ins_home_store(&mut self, home: u16, value: ValueId) -> Result<ValueId, MirError> {
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::HomeStore {
            dest,
            home,
            value: self.resolve(value),
        })?;
        Ok(dest)
    }

    /// Read a source local, inserting φs at sealed / incomplete joins.
    pub fn use_local(&mut self, local: LocalId, ty: MirTy) -> Result<ValueId, MirError> {
        let b = self.cur()?;
        let v = self.read_variable(local, ty, b);
        let generation = self.def_gen.get(&local).copied().unwrap_or(0);
        self.origins.insert(v, (local, generation));
        Ok(v)
    }

    /// The local and write a [`Self::use_local`] value was read from: two
    /// reads of one local with no [`Self::def_local`] of it between hold
    /// the same value, whatever SSA ids the reads got.
    pub fn read_origin(&self, v: ValueId) -> Option<(LocalId, u32)> {
        self.origins.get(&v).copied()
    }

    /// Field ops need a heapref object.
    fn field_object_ok(&self, object: ValueId) -> bool {
        self.resolve_ty(object) == MirTy::HeapRef
    }

    fn is_const_one(&self, v: ValueId) -> bool {
        let v = self.resolve(v);
        self.func.blocks.iter().flat_map(|b| b.insts.iter()).any(|i| {
            matches!(i, MirInst::Const { dest, c: MirConst::I64(1) } if *dest == v)
        })
    }

    fn is_int_const(&self, v: ValueId) -> bool {
        let v = self.resolve(v);
        self.func.blocks.iter().flat_map(|b| b.insts.iter()).any(|i| {
            matches!(i, MirInst::Const { dest, c: MirConst::I64(_) } if *dest == v)
        })
    }

    pub fn create_block(&mut self) -> BlockId {
        let id = BlockId(self.func.blocks.len() as u32);
        self.func.blocks.push(MirBlock::new(id));
        self.current_def.push(HashMap::default());
        self.sealed.push(false);
        self.preds.push(Vec::new());
        self.incomplete_phis.push(Vec::new());
        id
    }

    pub fn switch_to_block(&mut self, b: BlockId) {
        self.current = Some(b);
    }

    pub fn seal_block(&mut self, b: BlockId) {
        if self.sealed[b.index()] {
            return;
        }
        self.sealed[b.index()] = true;
        let pending = std::mem::take(&mut self.incomplete_phis[b.index()]);
        for (local, phi) in pending {
            self.add_phi_operands(local, phi, b);
        }
    }

    pub fn seal_all(&mut self) {
        let n = self.func.blocks.len();
        for i in 0..n {
            self.seal_block(BlockId(i as u32));
        }
    }

    /// The name of the body being built.
    pub fn func_name(&self) -> &str {
        &self.func.name
    }

    pub fn ins_const(&mut self, c: MirConst) -> Result<ValueId, MirError> {
        let dest = self.alloc(c.ty());
        self.push(MirInst::Const { dest, c })?;
        Ok(dest)
    }

    pub fn ins_binop(
        &mut self,
        op: MirBinOp,
        lhs: ValueId,
        rhs: ValueId,
    ) -> Result<ValueId, MirError> {
        let lt = self.resolve_ty(lhs);
        let rt = self.resolve_ty(rhs);
        let heap_bit = op.requires_int() && (lt.is_heap_word() || rt.is_heap_word());
        if heap_bit {
            if !matches!(op, MirBinOp::BitAnd | MirBinOp::BitOr | MirBinOp::Xor) {
                return Err(MirError::msg(format!("binop {op:?} on heap word")));
            }
            if !lt.is_heap_word() && lt != MirTy::I64 {
                return Err(MirError::msg(format!("binop operand types {lt} vs {rt}")));
            }
            if !rt.is_heap_word() && rt != MirTy::I64 {
                return Err(MirError::msg(format!("binop operand types {lt} vs {rt}")));
            }
        } else {
            if lt != rt {
                return Err(MirError::msg(format!("binop operand types {lt} vs {rt}")));
            }
            if !lt.is_numeric() || lt == MirTy::Bool {
                return Err(MirError::msg(format!("binop on {lt}")));
            }
            if op.requires_int() && !lt.is_int() {
                return Err(MirError::msg(format!("bitwise op on {lt}")));
            }
            if !op.takes(lt) {
                return Err(MirError::msg(format!("pow on {lt}")));
            }
        }
        let dest_ty = if heap_bit {
            match op {
                MirBinOp::BitOr => MirTy::NicheRes,
                // `word & 1` reads the niche Result tag; other masks untag.
                MirBinOp::BitAnd if self.is_const_one(lhs) || self.is_const_one(rhs) => {
                    MirTy::I64
                }
                MirBinOp::BitAnd => MirTy::HeapRef,
                _ => {
                    if lt.is_heap_word() {
                        lt
                    } else {
                        rt
                    }
                }
            }
        } else {
            lt
        };
        let dest = self.alloc(dest_ty);
        self.push(MirInst::Bin {
            dest,
            op,
            ty: dest_ty,
            lhs: self.resolve(lhs),
            rhs: self.resolve(rhs),
        })?;
        Ok(dest)
    }

    pub fn ins_cmp(
        &mut self,
        op: MirCmpOp,
        lhs: ValueId,
        rhs: ValueId,
    ) -> Result<ValueId, MirError> {
        let lt = self.resolve_ty(lhs);
        let rt = self.resolve_ty(rhs);
        let heap_cmp =
            (lt.is_heap_word() || rt.is_heap_word()) && matches!(op, MirCmpOp::Eq | MirCmpOp::Ne);
        if heap_cmp {
            let ok = |t: MirTy| t.is_heap_word() || t == MirTy::I64;
            if !ok(lt) || !ok(rt) {
                return Err(MirError::msg(format!("cmp types {lt} vs {rt}")));
            }
            // The dense compare is a word compare, but `==` on objects is structural
            // (strings by content, arrays and tuples element-wise). The two
            // agree only against an integer constant such as a niche `0`.
            if !self.is_int_const(lhs) && !self.is_int_const(rhs) {
                return Err(MirError::msg(format!("structural cmp {lt} vs {rt}")));
            }
        } else if lt != rt || !lt.is_numeric() || lt == MirTy::Bool {
            return Err(MirError::msg(format!("cmp types {lt} vs {rt}")));
        }
        if op.is_unsigned() && (heap_cmp || lt != MirTy::I64) {
            return Err(MirError::msg(format!("unsigned cmp of {lt}")));
        }
        let cmp_ty = if heap_cmp {
            if lt.is_heap_word() {
                lt
            } else {
                rt
            }
        } else {
            lt
        };
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::Cmp {
            dest,
            op,
            ty: cmp_ty,
            lhs: self.resolve(lhs),
            rhs: self.resolve(rhs),
        })?;
        Ok(dest)
    }

    /// Strict bool `&&` / `||` as `BitAnd` / `BitOr` on `Bool` (0/1) values.
    pub fn ins_bool_logic(
        &mut self,
        op: MirBinOp,
        lhs: ValueId,
        rhs: ValueId,
    ) -> Result<ValueId, MirError> {
        let (lt, rt) = (self.resolve_ty(lhs), self.resolve_ty(rhs));
        if lt != MirTy::Bool || rt != MirTy::Bool || !matches!(op, MirBinOp::BitAnd | MirBinOp::BitOr) {
            return Err(MirError::msg(format!("bool logic {op:?} on {lt}, {rt}")));
        }
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::Bin {
            dest,
            op,
            ty: MirTy::Bool,
            lhs: self.resolve(lhs),
            rhs: self.resolve(rhs),
        })?;
        Ok(dest)
    }

    pub fn ins_neg(&mut self, src: ValueId) -> Result<ValueId, MirError> {
        let t = self.resolve_ty(src);
        if !t.is_int() && !t.is_float() {
            return Err(MirError::msg(format!("neg on {t}")));
        }
        let dest = self.alloc(t);
        self.push(MirInst::Unary {
            dest,
            op: MirUnaryOp::Neg,
            src: self.resolve(src),
        })?;
        Ok(dest)
    }

    pub fn ins_not(&mut self, src: ValueId) -> Result<ValueId, MirError> {
        let t = self.resolve_ty(src);
        // `!` is truthiness: bool, i64, or a niche/heap word (`0` / ptr).
        if t != MirTy::Bool && !t.is_int() && !t.is_heap_word() {
            return Err(MirError::msg(format!("lnot on {t}")));
        }
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::Unary {
            dest,
            op: MirUnaryOp::Not,
            src: self.resolve(src),
        })?;
        Ok(dest)
    }

    pub fn ins_cast(
        &mut self,
        kind: MirCastKind,
        to: MirTy,
        src: ValueId,
    ) -> Result<ValueId, MirError> {
        let from = self.resolve_ty(src);
        if !kind.allows(from, to) {
            return Err(MirError::msg(format!("illegal cast {from} -> {to}")));
        }
        // A word read as an object is no number, whatever its type said:
        // the tuple a generic call hands back in one word.
        if kind == MirCastKind::Word && to == MirTy::HeapRef {
            let src = self.resolve(src);
            self.func.scalar_words.remove(&src);
        }
        let dest = self.alloc(to);
        self.push(MirInst::Cast {
            dest,
            kind,
            to,
            src: self.resolve(src),
        })?;
        Ok(dest)
    }

    pub fn ins_host_invoke(
        &mut self,
        native_id: u16,
        args: Vec<ValueId>,
    ) -> Result<ValueId, MirError> {
        self.ins_host_invoke_layout(native_id, args, 0)
    }

    pub fn ins_host_invoke_layout(
        &mut self,
        native_id: u16,
        args: Vec<ValueId>,
        layout: u8,
    ) -> Result<ValueId, MirError> {
        self.ins_host_invoke_as(native_id, args, layout, None)
    }

    /// HostInvoke whose result is typed `ret` when given: a generic word
    /// edge (no precise spec) may name the heap word the checker knows it
    /// returns; a precise spec must agree.
    pub fn ins_host_invoke_as(
        &mut self,
        native_id: u16,
        args: Vec<ValueId>,
        layout: u8,
        ret: Option<MirTy>,
    ) -> Result<ValueId, MirError> {
        if !super::host_allow::dense_host_layout_ok(layout) {
            return Err(MirError::msg(format!("host {native_id} layout {layout}")));
        }
        let spec = if self.allow_effects || self.allow_host_edges {
            super::host_allow::host_edge_spec(native_id)
        } else {
            super::host_allow::host_spec(native_id)
        }
        .ok_or_else(|| MirError::msg(format!("host {native_id} is not a typed MIR edge")))?;
        if !super::host_allow::host_arity_ok(native_id, spec.args.len(), args.len()) {
            return Err(MirError::msg(format!(
                "host {} arity {} vs {}",
                spec.name,
                spec.args.len(),
                args.len()
            )));
        }
        let args: Vec<ValueId> = args.into_iter().map(|v| self.resolve(v)).collect();
        // A variadic native's extra arguments are Value words.
        let extra = std::iter::repeat_n(MirTy::I64, args.len().saturating_sub(spec.args.len()));
        for (i, (&a, ty)) in args.iter().zip(spec.args.iter().copied().chain(extra)).enumerate() {
            let actual = self.resolve_ty(a);
            if !super::host_allow::host_arg_ok(native_id, ty, actual) {
                return Err(MirError::msg(format!(
                    "host {} arg {i} is {} vs {ty}",
                    spec.name,
                    self.resolve_ty(a)
                )));
            }
        }
        let ret = match ret {
            None => spec.ret,
            // A generic edge's boxed result may be a heap reference, as its
            // arguments may.
            Some(t) if super::host_allow::host_result_ok(native_id, spec.ret, t) => t,
            // A two-word result's payload is any word.
            Some(t) if u32::from(layout) == common::HOST_ENUM_LAYOUT_PAIR && t.is_word_lane() => t,
            Some(t) => {
                return Err(MirError::msg(format!("host {} result {t} vs {}", spec.name, spec.ret)));
            }
        };
        let dest = self.alloc(ret);
        self.push(MirInst::HostInvoke {
            dest,
            dest_hi: None,
            native_id,
            layout,
            args,
        })?;
        Ok(dest)
    }

    /// [`Self::ins_host_invoke_as`] of a two-word result
    /// (`common::HOST_ENUM_LAYOUT_PAIR`): its payload word, typed `lo`, and
    /// its tag.
    pub fn ins_host_invoke_pair(&mut self, native_id: u16, args: Vec<ValueId>, lo: MirTy) -> Result<(ValueId, ValueId), MirError> {
        let layout = common::HOST_ENUM_LAYOUT_PAIR as u8;
        let dest = self.ins_host_invoke_as(native_id, args, layout, Some(lo))?;
        let hi = self.alloc(MirTy::I64);
        let b = self.cur()?;
        match self.func.block_mut(b).insts.last_mut() {
            Some(MirInst::HostInvoke { dest: d, dest_hi, .. }) if *d == dest => *dest_hi = Some(hi),
            _ => return Err(MirError::msg("host pair call")),
        }
        self.func.value_locs.insert(hi, self.pending_loc);
        Ok((dest, hi))
    }

    /// An FFI opcode over `args` (its stack operands in push order): the
    /// boxed `Result` it pushes. It may run a callback, so the frame's
    /// slots are snapshot as for an impure host.
    pub fn ins_ffi(&mut self, op: super::inst::MirFfiOp, operand: u32, args: Vec<ValueId>) -> Result<ValueId, MirError> {
        let args: Vec<ValueId> = args.into_iter().map(|v| self.resolve(v)).collect();
        for (i, &a) in args.iter().enumerate() {
            if !self.resolve_ty(a).is_word_lane() {
                return Err(MirError::msg(format!("ffi {} arg {i} is {}", op.as_str(), self.resolve_ty(a))));
            }
        }
        let dest = self.alloc(MirTy::HeapRef);
        self.push(MirInst::Ffi { dest, op, operand, args })?;
        Ok(dest)
    }

    /// A call of an `extern` function: `args` are its library and function
    /// id words, then its arguments; the result is a `ret` word.
    pub fn ins_extern_call(&mut self, sig: super::inst::MirExternSig, args: Vec<ValueId>, ret: MirTy) -> Result<ValueId, MirError> {
        let args: Vec<ValueId> = args.into_iter().map(|v| self.resolve(v)).collect();
        for (i, &a) in args.iter().enumerate() {
            if !self.resolve_ty(a).is_word_lane() {
                return Err(MirError::msg(format!("extern {} arg {i} is {}", sig.symbol, self.resolve_ty(a))));
            }
        }
        let dest = self.alloc(ret);
        self.push(MirInst::ExternCall { dest, sig: Box::new(sig), args })?;
        Ok(dest)
    }

    pub fn ins_call(
        &mut self,
        target: crate::bodies::Label,
        args: Vec<ValueId>,
        abi: &crate::layout::CallAbi,
    ) -> Result<(ValueId, Option<ValueId>), MirError> {
        self.ins_call_more(target, args, abi, &[]).map(|(dest, dest_hi, _)| (dest, dest_hi))
    }

    /// [`Self::ins_call`] of a callee that returns more than two words:
    /// `more` types words 3.. (`MirInst::Call::dest_more`), which needs the
    /// two-word `abi.ret_hi`.
    pub fn ins_call_more(
        &mut self,
        target: crate::bodies::Label,
        args: Vec<ValueId>,
        abi: &crate::layout::CallAbi,
        more: &[MirTy],
    ) -> Result<(ValueId, Option<ValueId>, Vec<ValueId>), MirError> {
        if !more.is_empty() && abi.ret_hi.is_none() {
            return Err(MirError::msg("call of more than two words without a second"));
        }
        if more.len() > super::MAX_CALL_RET_MORE {
            return Err(MirError::msg(format!("call returns {} words", 2 + more.len())));
        }
        if let Some(ty) = more.iter().find(|t| !t.is_word_lane()) {
            return Err(MirError::msg(format!("call result word is {ty}")));
        }
        if abi.params.len() != args.len() {
            return Err(MirError::msg(format!(
                "call arity {} vs {}",
                abi.params.len(),
                args.len()
            )));
        }
        let args: Vec<ValueId> = args.into_iter().map(|v| self.resolve(v)).collect();
        if !abi.ret.is_word_lane() {
            return Err(MirError::msg(format!("call dest is {}", abi.ret)));
        }
        for (i, (&a, &ty)) in args.iter().zip(abi.params.iter()).enumerate() {
            // A generic host word is typed `i64` but may hold a heap pointer
            // (`to_bytes`), as `host_arg_ok` allows; lanes are `Value` slots.
            let actual = self.resolve_ty(a);
            if actual != ty && !(actual == MirTy::I64 && ty == MirTy::HeapRef) {
                return Err(MirError::msg(format!(
                    "call arg {i} is {} vs {ty}",
                    self.resolve_ty(a)
                )));
            }
            if !ty.is_word_lane() {
                return Err(MirError::msg(format!("call arg {i} is {ty}")));
            }
        }
        let dest = self.alloc(abi.ret);
        let dest_hi = match abi.ret_hi {
            Some(ty) => {
                if !ty.is_word_lane() {
                    return Err(MirError::msg(format!("call hi dest is {ty}")));
                }
                Some(self.alloc(ty))
            }
            None => None,
        };
        let dest_more: Vec<ValueId> = more.iter().map(|&ty| self.alloc(ty)).collect();
        self.push(MirInst::Call {
            dest,
            dest_hi,
            dest_more: dest_more.clone(),
            target,
            args,
        })?;
        if self.region_call {
            self.func.region_calls.insert(dest);
        }
        Ok((dest, dest_hi, dest_more))
    }

    /// `CallIndirect`: call the function value `callee` (or an `i64` code
    /// pointer) with `args`, its one-word result typed `ret`.
    pub fn ins_call_indirect(&mut self, callee: ValueId, args: Vec<ValueId>, ret: MirTy) -> Result<ValueId, MirError> {
        self.ins_call_indirect_dicts(callee, args, 0, ret)
    }

    /// [`Self::ins_call_indirect`] whose last `dicts` arguments are
    /// instance dictionaries a `PolyFn` callee takes.
    pub fn ins_call_indirect_dicts(&mut self, callee: ValueId, args: Vec<ValueId>, dicts: u32, ret: MirTy) -> Result<ValueId, MirError> {
        self.call_indirect(callee, args, dicts, ret, None).map(|(dest, _)| dest)
    }

    /// [`Self::ins_call_indirect`] of a two-word result, its words typed
    /// `lo` / `hi`: the callee's two-word twin, or the callee then
    /// `unpair` on its one word ([`MirInst::CallIndirect`]).
    pub fn ins_call_indirect_pair(
        &mut self,
        callee: ValueId,
        args: Vec<ValueId>,
        (lo, hi): (MirTy, MirTy),
        unpair: crate::bodies::Label,
    ) -> Result<(ValueId, ValueId), MirError> {
        let (dest, h) = self.call_indirect(callee, args, 0, lo, Some((hi, unpair)))?;
        Ok((dest, h.expect("a pair call's second word")))
    }

    fn call_indirect(
        &mut self,
        callee: ValueId,
        args: Vec<ValueId>,
        dicts: u32,
        ret: MirTy,
        pair: Option<(MirTy, crate::bodies::Label)>,
    ) -> Result<(ValueId, Option<ValueId>), MirError> {
        if dicts as usize > args.len() {
            return Err(MirError::msg("CallIndirect dicts exceed args".to_string()));
        }
        // A function value, or a dictionary method's code pointer.
        if !matches!(self.resolve_ty(callee), MirTy::HeapRef | MirTy::I64) {
            return Err(MirError::msg(format!("CallIndirect callee is {}", self.resolve_ty(callee))));
        }
        let args: Vec<ValueId> = args.into_iter().map(|v| self.resolve(v)).collect();
        for (i, &a) in args.iter().enumerate() {
            if !self.resolve_ty(a).is_word_lane() {
                return Err(MirError::msg(format!("CallIndirect arg {i} is {}", self.resolve_ty(a))));
            }
        }
        if !ret.is_word_lane() {
            return Err(MirError::msg(format!("CallIndirect dest is {ret}")));
        }
        if let Some((hi, _)) = pair
            && !hi.is_word_lane()
        {
            return Err(MirError::msg(format!("CallIndirect second word is {hi}")));
        }
        let dest = self.alloc(ret);
        let pair = pair.map(|(hi, unpair)| (self.alloc(hi), unpair));
        self.push(MirInst::CallIndirect {
            dest,
            callee: self.resolve(callee),
            args,
            dicts,
            pair,
        })?;
        Ok((dest, pair.map(|(h, _)| h)))
    }

    /// Stack-join φ for values carried across CFG edges (I2 match diamonds).
    pub fn ins_stack_phi(&mut self, args: Vec<(BlockId, ValueId)>) -> Result<ValueId, MirError> {
        if args.is_empty() {
            return Err(MirError::msg("empty stack phi"));
        }
        let ty = self.resolve_ty(args[0].1);
        let dest = self.alloc(ty);
        let mut args: Vec<(BlockId, ValueId)> = args
            .into_iter()
            .map(|(b, v)| (b, self.resolve(v)))
            .collect();
        args.sort_by_key(|(b, _)| *b);
        self.push(MirInst::Phi { dest, ty, args })?;
        Ok(dest)
    }

    pub fn jump(&mut self, dest: BlockId) -> Result<(), MirError> {
        let src = self.cur()?;
        self.add_edge(src, dest);
        self.set_term(Terminator::Jump { dest })
    }

    pub fn jump_if_match(
        &mut self,
        scrutinee: ValueId,
        tag: u32,
        payloads: Vec<ValueId>,
        taken: BlockId,
        not_taken: BlockId,
    ) -> Result<(), MirError> {
        let st = self.resolve_ty(scrutinee);
        if !st.is_specialized() {
            return Err(MirError::msg(format!("JumpIfMatch scrutinee is {st}")));
        }
        let src = self.cur()?;
        self.add_edge(src, taken);
        self.add_edge(src, not_taken);
        self.set_term(Terminator::JumpIfMatch {
            scrutinee: self.resolve(scrutinee),
            tag,
            payloads: payloads.into_iter().map(|v| self.resolve(v)).collect(),
            taken,
            not_taken,
        })
    }

    pub fn ins_match_payload(
        &mut self,
        scrutinee: ValueId,
        index: u32,
        ty: MirTy,
    ) -> Result<ValueId, MirError> {
        if !ty.is_specialized() {
            return Err(MirError::msg(format!("MatchPayload type {ty}")));
        }
        let dest = self.alloc(ty);
        self.push(MirInst::MatchPayload {
            dest,
            scrutinee: self.resolve(scrutinee),
            index,
        })?;
        Ok(dest)
    }

    /// Heap LoadField of slot `index`. `object` is heapref; dest is the
    /// field word.
    pub fn ins_product_load(
        &mut self,
        object: ValueId,
        index: u32,
        dest_ty: MirTy,
    ) -> Result<ValueId, MirError> {
        if !self.field_object_ok(object) {
            return Err(MirError::msg(format!(
                "ProductLoad object {}",
                self.resolve_ty(object)
            )));
        }
        if !dest_ty.is_specialized() {
            return Err(MirError::msg(format!("ProductLoad dest {dest_ty}")));
        }
        let dest = self.alloc(dest_ty);
        self.push(MirInst::ProductLoad {
            dest,
            object: self.resolve(object),
            slot: index,
        })?;
        Ok(dest)
    }

    /// Heap SetField of slot `index`. Dest is the stored value (TOS after
    /// the op).
    pub fn ins_heap_field_store(
        &mut self,
        object: ValueId,
        value: ValueId,
        index: u32,
    ) -> Result<ValueId, MirError> {
        self.ins_field_store(object, value, index, false)
    }

    /// [`Self::ins_heap_field_store`] of a field whose static type is a
    /// number when `scalar` (`MirInst::HeapFieldStore::scalar`).
    pub fn ins_field_store(
        &mut self,
        object: ValueId,
        value: ValueId,
        index: u32,
        scalar: bool,
    ) -> Result<ValueId, MirError> {
        if !self.field_object_ok(object) {
            return Err(MirError::msg(format!(
                "HeapFieldStore object {}",
                self.resolve_ty(object)
            )));
        }
        let ty = self.resolve_ty(value);
        if !ty.is_specialized() {
            return Err(MirError::msg(format!("HeapFieldStore value {ty}")));
        }
        // Only a number word is stored as one (a boxed word is an object).
        let scalar = scalar && matches!(ty, MirTy::I64 | MirTy::F64 | MirTy::Bool);
        let dest = self.alloc(ty);
        let value = self.resolve(value);
        self.push(MirInst::HeapFieldStore {
            dest,
            object: self.resolve(object),
            value,
            index,
            scalar,
            owned: None,
        })?;
        Ok(dest)
    }

    /// Heap index load (S3). `array` is `heapref`; `index` is `i64`.
    pub fn ins_index(
        &mut self,
        array: ValueId,
        index: ValueId,
        dest_ty: MirTy,
        unchecked: bool,
    ) -> Result<ValueId, MirError> {
        let at = self.resolve_ty(array);
        if at != MirTy::HeapRef && at != MirTy::Value {
            return Err(MirError::msg(format!("Index array is {at}")));
        }
        let it = self.resolve_ty(index);
        if !it.is_int() {
            return Err(MirError::msg(format!("Index index is {it}")));
        }
        if !dest_ty.is_word_lane() {
            return Err(MirError::msg(format!("Index dest is {dest_ty}")));
        }
        let dest = self.alloc(dest_ty);
        self.push(MirInst::Index {
            dest,
            array: self.resolve(array),
            index: self.resolve(index),
            unchecked,
        })?;
        Ok(dest)
    }

    /// Element `index` of a lane array: its two words, typed `lo` / `hi`.
    pub fn ins_lane_index(&mut self, array: ValueId, index: ValueId, lo: MirTy, hi: MirTy) -> Result<(ValueId, ValueId), MirError> {
        let w = self.ins_lane_index_words(array, index, &[lo, hi], MirLaneShape::default())?;
        Ok((w[0], w[1]))
    }

    /// Element `index` of a lane array of `tys.len()` words per element
    /// (two, or a wide element's three to sixteen, boxed as `shape` says):
    /// its words, typed `tys`.
    pub fn ins_lane_index_words(&mut self, array: ValueId, index: ValueId, tys: &[MirTy], shape: MirLaneShape) -> Result<Vec<ValueId>, MirError> {
        if self.resolve_ty(array) != MirTy::HeapRef || !self.resolve_ty(index).is_int() {
            return Err(MirError::msg("LaneIndex operand type"));
        }
        if !(2..=2 + super::MAX_RET_MORE).contains(&tys.len()) || tys.iter().any(|t| !t.is_word_lane()) {
            return Err(MirError::msg(format!("LaneIndex dest is {tys:?}")));
        }
        let words: Vec<ValueId> = tys.iter().map(|&t| self.alloc(t)).collect();
        // A two-word element's read needs no shape.
        let shape = if tys.len() > 2 { shape } else { MirLaneShape::default() };
        self.push(MirInst::LaneIndex { dest: words[0], dest_hi: words[1], dest_more: words[2..].to_vec(), array: self.resolve(array), index: self.resolve(index), shape })?;
        Ok(words)
    }

    /// Store `words` (an element's two words, or a wide element's three or
    /// four) as element `index` of a lane array.
    pub fn ins_lane_store_words(&mut self, array: ValueId, index: ValueId, words: &[ValueId], shape: MirLaneShape) -> Result<ValueId, MirError> {
        if self.resolve_ty(array) != MirTy::HeapRef || !self.resolve_ty(index).is_int() {
            return Err(MirError::msg("LaneStore operand type"));
        }
        let words = self.lane_words(words, "LaneStore")?;
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::LaneStore { dest, array: self.resolve(array), index: self.resolve(index), lo: words[0], hi: words[1], more: words[2..].to_vec(), shape })?;
        Ok(dest)
    }

    /// Append the element of `words` (two, or a wide element's three or
    /// four) to a lane array in place (a safepoint, as
    /// [`Self::ins_array_push`]).
    pub fn ins_lane_push_words(&mut self, array: ValueId, words: &[ValueId], shape: MirLaneShape) -> Result<ValueId, MirError> {
        if self.resolve_ty(array) != MirTy::HeapRef {
            return Err(MirError::msg("LanePush array type"));
        }
        let words = self.lane_words(words, "LanePush")?;
        let dest = self.alloc(MirTy::HeapRef);
        self.push(MirInst::LanePush { dest, array: self.resolve(array), lo: words[0], hi: words[1], more: words[2..].to_vec(), shape })?;
        Ok(dest)
    }

    /// A lane element's words, resolved: two to four word lanes.
    fn lane_words(&mut self, words: &[ValueId], op: &str) -> Result<Vec<ValueId>, MirError> {
        if !(2..=2 + super::MAX_RET_MORE).contains(&words.len()) || words.iter().any(|&w| !self.resolve_ty(w).is_word_lane()) {
            return Err(MirError::msg(format!("{op} value type")));
        }
        Ok(words.iter().map(|&w| self.resolve(w)).collect())
    }

    /// A lane array turned into one word per element in place (a
    /// safepoint, as [`Self::ins_array_push`]).
    pub fn ins_lanes_to_words(&mut self, array: ValueId, shape: MirLaneShape) -> Result<ValueId, MirError> {
        if self.resolve_ty(array) != MirTy::HeapRef {
            return Err(MirError::msg("LanesToWords array type"));
        }
        let dest = self.alloc(MirTy::HeapRef);
        self.push(MirInst::LanesToWords { dest, array: self.resolve(array), shape })?;
        Ok(dest)
    }

    /// Heap index store (S3). Dest is the stored value.
    pub fn ins_store_index(
        &mut self,
        array: ValueId,
        index: ValueId,
        value: ValueId,
        unchecked: bool,
    ) -> Result<ValueId, MirError> {
        self.ins_index_store(array, index, value, unchecked, false)
    }

    /// [`Self::ins_store_index`] of an element whose static type is a
    /// number when `scalar` (`MirInst::StoreIndex::scalar`).
    pub fn ins_index_store(
        &mut self,
        array: ValueId,
        index: ValueId,
        value: ValueId,
        unchecked: bool,
        scalar: bool,
    ) -> Result<ValueId, MirError> {
        let at = self.resolve_ty(array);
        if at != MirTy::HeapRef && at != MirTy::Value {
            return Err(MirError::msg(format!("StoreIndex array is {at}")));
        }
        let it = self.resolve_ty(index);
        if !it.is_int() {
            return Err(MirError::msg(format!("StoreIndex index is {it}")));
        }
        let vt = self.resolve_ty(value);
        if !vt.is_word_lane() {
            return Err(MirError::msg(format!("StoreIndex value is {vt}")));
        }
        // Only a number word is stored as one (a boxed word is an object).
        let scalar = scalar && matches!(vt, MirTy::I64 | MirTy::F64 | MirTy::Bool);
        let dest = self.alloc(vt);
        self.push(MirInst::StoreIndex {
            dest,
            array: self.resolve(array),
            index: self.resolve(index),
            value: self.resolve(value),
            unchecked,
            scalar,
            owned: None,
        })?;
        Ok(dest)
    }

    /// Structural `ArrayLen` (S3).
    pub fn ins_array_len(&mut self, array: ValueId) -> Result<ValueId, MirError> {
        let at = self.resolve_ty(array);
        if at != MirTy::HeapRef && at != MirTy::Value {
            return Err(MirError::msg(format!("ArrayLen array is {at}")));
        }
        let dest = self.alloc(MirTy::I64);
        self.push(MirInst::ArrayLen {
            dest,
            array: self.resolve(array),
        })?;
        Ok(dest)
    }

    /// `ResumeCoro` (C2b). Dest type is the yield word.
    pub fn ins_resume_coro(
        &mut self,
        handle: ValueId,
        send: Option<ValueId>,
        dest_ty: MirTy,
    ) -> Result<ValueId, MirError> {
        let ht = self.resolve_ty(handle);
        if ht != MirTy::HeapRef && ht != MirTy::Value {
            return Err(MirError::msg(format!("ResumeCoro handle is {ht}")));
        }
        if let Some(s) = send {
            let st = self.resolve_ty(s);
            if !st.is_word_lane() && st != MirTy::Value {
                return Err(MirError::msg(format!("ResumeCoro send is {st}")));
            }
        }
        if !dest_ty.is_word_lane() && dest_ty != MirTy::Value {
            return Err(MirError::msg(format!("ResumeCoro dest is {dest_ty}")));
        }
        let dest = self.alloc(dest_ty);
        self.push(MirInst::ResumeCoro {
            dest,
            handle: self.resolve(handle),
            send: send.map(|s| self.resolve(s)),
        })?;
        Ok(dest)
    }

    /// `YieldCoro` / `YieldFromCoro` of `value`. With `receive`, dest is
    /// the sent word typed `recv_ty`; otherwise a `bool` token.
    pub fn ins_yield(
        &mut self,
        value: ValueId,
        from: bool,
        receive: Option<MirTy>,
    ) -> Result<ValueId, MirError> {
        let vt = self.resolve_ty(value);
        if !vt.is_word_lane() || (from && vt != MirTy::HeapRef) {
            return Err(MirError::msg(format!("Yield value is {vt}")));
        }
        if from && receive.is_some_and(|ty| ty != MirTy::HeapRef) {
            return Err(MirError::msg("YieldFrom receives a completion step"));
        }
        let dest_ty = receive.unwrap_or(MirTy::Bool);
        if !dest_ty.is_word_lane() {
            return Err(MirError::msg(format!("Yield dest is {dest_ty}")));
        }
        let dest = self.alloc(dest_ty);
        self.push(MirInst::Yield {
            missing: None,
            dest,
            value: self.resolve(value),
            from,
            receive: receive.is_some(),
        })?;
        Ok(dest)
    }

    /// `DoneCoro` (C2b). Dest is `bool`.
    pub fn ins_done_coro(&mut self, handle: ValueId) -> Result<ValueId, MirError> {
        let ht = self.resolve_ty(handle);
        if ht != MirTy::HeapRef && ht != MirTy::Value {
            return Err(MirError::msg(format!("DoneCoro handle is {ht}")));
        }
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::DoneCoro {
            dest,
            handle: self.resolve(handle),
        })?;
        Ok(dest)
    }

    /// `LoadStatic slot`: the static's word, typed `ty`.
    pub fn ins_load_static(&mut self, slot: u32, ty: MirTy) -> Result<ValueId, MirError> {
        if !ty.is_word_lane() {
            return Err(MirError::msg(format!("LoadStatic dest is {ty}")));
        }
        let dest = self.alloc(ty);
        self.push(MirInst::LoadStatic { dest, slot })?;
        Ok(dest)
    }

    /// `StoreStatic slot`: write `value`. Dest is a `bool` unit token.
    pub fn ins_store_static(&mut self, slot: u32, value: ValueId) -> Result<ValueId, MirError> {
        let vt = self.resolve_ty(value);
        if !vt.is_word_lane() {
            return Err(MirError::msg(format!("StoreStatic value is {vt}")));
        }
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::StoreStatic {
            dest,
            slot,
            value: self.resolve(value),
        })?;
        Ok(dest)
    }

    /// Zero the frame word holding `value`. Dest is a `bool` unit token.
    pub fn ins_clear_word(&mut self, value: ValueId) -> Result<ValueId, MirError> {
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::ClearWord {
            dest,
            value: self.resolve(value),
        })?;
        Ok(dest)
    }

    /// [`MirInst::KeepAlive`] of `value`.
    pub fn ins_keep_alive(&mut self, value: ValueId) -> Result<ValueId, MirError> {
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::KeepAlive {
            dest,
            value: self.resolve(value),
        })?;
        Ok(dest)
    }

    /// `Panic` of the string `msg`, then [`Terminator::Unreachable`]: the
    /// current block ends here.
    pub fn panic(&mut self, msg: ValueId) -> Result<(), MirError> {
        self.panic_as(msg, true)
    }

    /// [`Self::panic`], explicit or a compiler-made check's (#2859).
    pub fn panic_as(&mut self, msg: ValueId, explicit: bool) -> Result<(), MirError> {
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::Panic {
            dest,
            msg: self.resolve(msg),
            explicit,
        })?;
        self.set_term(Terminator::Unreachable)
    }

    /// [`Terminator::Unreachable`]: no path reaches the end of the current
    /// block.
    pub fn unreachable(&mut self) -> Result<(), MirError> {
        self.set_term(Terminator::Unreachable)
    }

    /// Whether every path from the entry to the current block defines
    /// `local` (a known predecessor that does not leads to one that does).
    pub fn local_defined(&self, local: LocalId) -> bool {
        let Ok(start) = self.cur() else {
            return false;
        };
        let mut seen = vec![false; self.func.blocks.len()];
        let mut todo = vec![start];
        while let Some(b) = todo.pop() {
            if std::mem::replace(&mut seen[b.index()], true) || self.current_def[b.index()].contains_key(&local) {
                continue;
            }
            if self.preds[b.index()].is_empty() {
                return false;
            }
            todo.extend(self.preds[b.index()].iter().copied());
        }
        true
    }

    /// Whether block `def` dominates the current block: every path from
    /// the entry to it passes `def`, over the predecessors known so far.
    /// A loop head's back edges come later, but they come from inside the
    /// loop, which the head's other predecessors already decide (the
    /// source is structured: no edge enters a loop but at its head).
    pub fn dominates_current(&self, def: BlockId) -> bool {
        let Ok(start) = self.cur() else {
            return false;
        };
        let mut seen = vec![false; self.func.blocks.len()];
        let mut todo = vec![start];
        while let Some(b) = todo.pop() {
            if b == def || std::mem::replace(&mut seen[b.index()], true) {
                continue;
            }
            if self.preds[b.index()].is_empty() {
                return false;
            }
            todo.extend(self.preds[b.index()].iter().copied());
        }
        true
    }

    /// `v` after φ / copy substitution.
    pub fn resolved(&self, v: ValueId) -> ValueId {
        self.resolve(v)
    }

    /// In-place grow (B6). Dest is `heapref`. Pair with [`Self::ins_gc_barrier`].
    pub fn ins_array_push(
        &mut self,
        array: ValueId,
        value: ValueId,
    ) -> Result<ValueId, MirError> {
        let at = self.resolve_ty(array);
        if at != MirTy::HeapRef && at != MirTy::Value {
            return Err(MirError::msg(format!("ArrayPush array is {at}")));
        }
        let vt = self.resolve_ty(value);
        if !vt.is_word_lane() && vt != MirTy::Value {
            return Err(MirError::msg(format!("ArrayPush value is {vt}")));
        }
        let dest = self.alloc(MirTy::HeapRef);
        self.push(MirInst::ArrayPush {
            dest,
            array: self.resolve(array),
            value: self.resolve(value),
            owned: None,
        })?;
        Ok(dest)
    }

    /// Heap alloc (I5). Dest is `heapref`. Does not emit a barrier; call
    /// [`Self::ins_gc_barrier`] so the safepoint edge is visible.
    pub fn ins_alloc(
        &mut self,
        kind: super::inst::MirAllocKind,
        elems: Vec<ValueId>,
    ) -> Result<ValueId, MirError> {
        self.ins_alloc_kinds(kind, elems, 0)
    }

    /// [`Self::ins_alloc`] with construction word kinds (see
    /// [`MirInst::Alloc`]'s `kinds`).
    pub fn ins_alloc_kinds(
        &mut self,
        kind: super::inst::MirAllocKind,
        elems: Vec<ValueId>,
        kinds: common::PackedKinds,
    ) -> Result<ValueId, MirError> {
        let elems: Vec<ValueId> = elems.into_iter().map(|v| self.resolve(v)).collect();
        for (i, &e) in elems.iter().enumerate() {
            if !self.resolve_ty(e).is_specialized() {
                return Err(MirError::msg(format!(
                    "Alloc elem {i} is {}",
                    self.resolve_ty(e)
                )));
            }
        }
        let dest = self.alloc(MirTy::HeapRef);
        self.push(MirInst::Alloc { dest, kind, elems, kinds })?;
        if self.region {
            self.func.region_allocs.insert(dest);
        }
        Ok(dest)
    }

    /// GC safepoint (I5) after the allocating op that made `object`. Dest
    /// is that word from the safepoint on ([`super::barrier_pairs`]).
    pub fn ins_gc_barrier(&mut self, kind: super::inst::MirGcKind, object: ValueId) -> Result<ValueId, MirError> {
        let object = self.resolve(object);
        if !self.resolve_ty(object).is_heap_word() {
            return Err(MirError::msg(format!("GcBarrier object is {}", self.resolve_ty(object))));
        }
        let dest = self.alloc(MirTy::HeapRef);
        self.push(MirInst::GcBarrier { dest, kind, object })?;
        Ok(dest)
    }

    /// Const string-table push (I4 / Q9 R1).
    /// `CodePtr` of the function at `target`: an `int` word.
    pub fn ins_code_ptr(&mut self, target: crate::bodies::Label) -> Result<ValueId, MirError> {
        let dest = self.alloc(MirTy::I64);
        self.push(MirInst::CodePtr { dest, target })?;
        Ok(dest)
    }

    pub fn ins_string(&mut self, idx: u32) -> Result<ValueId, MirError> {
        let dest = self.alloc(MirTy::HeapRef);
        self.push(MirInst::String { dest, idx })?;
        Ok(dest)
    }

    /// `PRINT` of the string `src` (I4 / Q9 R1). Returns the `bool` unit token.
    pub fn ins_print(&mut self, src: ValueId) -> Result<ValueId, MirError> {
        let src = self.resolve(src);
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::Print { dest, src })?;
        Ok(dest)
    }

    /// `FreeEarly` of `value`'s object (and what it reaches when `deep`).
    pub fn ins_free_early(&mut self, value: ValueId, deep: bool) -> Result<ValueId, MirError> {
        let value = self.resolve(value);
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::FreeEarly { dest, value, deep })?;
        Ok(dest)
    }

    /// `STRINGIFY` of `src` ([`MirInst::Stringify`]): a new string.
    /// Copy-on-write share (`unique: false`) or unique of `src`'s object:
    /// the same word, or a copy's for unique. Pair with a GC barrier.
    pub fn ins_cow(&mut self, src: ValueId, unique: bool) -> Result<ValueId, MirError> {
        self.ins_cow_at(src, unique, None)
    }

    /// [`MirInst::Cow`]; with `field`, unique field `field` of object `src`
    /// in place.
    pub fn ins_cow_at(&mut self, src: ValueId, unique: bool, field: Option<u32>) -> Result<ValueId, MirError> {
        let src = self.resolve(src);
        let dest = self.alloc(MirTy::HeapRef);
        self.push(MirInst::Cow { dest, src, unique, field })?;
        Ok(dest)
    }

    /// [`MirInst::CowIndex`]: unique element `index` of `array` in place.
    pub fn ins_cow_index(&mut self, array: ValueId, index: ValueId) -> Result<ValueId, MirError> {
        let (array, index) = (self.resolve(array), self.resolve(index));
        let at = self.resolve_ty(array);
        if at != MirTy::HeapRef {
            return Err(MirError::msg(format!("CowIndex array is {at}")));
        }
        if !self.resolve_ty(index).is_int() {
            return Err(MirError::msg("CowIndex index is no int"));
        }
        let dest = self.alloc(MirTy::HeapRef);
        self.push(MirInst::CowIndex { dest, array, index })?;
        Ok(dest)
    }

    /// [`MirInst::CowPin`] of `src`: whether its object was pinned.
    pub fn ins_cow_pin(&mut self, src: ValueId) -> Result<ValueId, MirError> {
        let src = self.resolve(src);
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::CowPin { dest, src })?;
        Ok(dest)
    }

    /// [`MirInst::CowUnpin`] of `src`, with what its pin gave (`saved`).
    pub fn ins_cow_unpin(&mut self, src: ValueId, saved: ValueId) -> Result<ValueId, MirError> {
        let (src, saved) = (self.resolve(src), self.resolve(saved));
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::CowUnpin { dest, src, saved })?;
        Ok(dest)
    }

    /// `STRINGIFY` of `src`, an immediate of static scalar type `tag`
    /// (`ValueTag`) or, with `None`, a word the runtime inspects.
    pub fn ins_stringify(&mut self, src: ValueId, tag: Option<u32>) -> Result<ValueId, MirError> {
        if !self.resolve_ty(src).is_specialized() {
            return Err(MirError::msg("Stringify type".to_string()));
        }
        let dest = self.alloc(MirTy::HeapRef);
        self.push(MirInst::Stringify {
            dest,
            src: self.resolve(src),
            tag,
        })?;
        Ok(dest)
    }

    /// `v` as the word a generic edge passes (a shared body's bare type
    /// parameter, a dictionary or closure adapter's argument or result):
    /// a heap or `i64` word as it is, a `float` or `bool` as its `i64`
    /// bits. Words cross those edges in their own representation
    /// (`rep(T)`, docs/internals/layout.md), never boxed; the other side
    /// reads them back with [`Self::ins_word_as`].
    pub fn ins_word(&mut self, v: ValueId) -> Result<ValueId, MirError> {
        match self.resolve_ty(v) {
            MirTy::F64 | MirTy::Bool => self.ins_cast(MirCastKind::Word, MirTy::I64, v),
            _ => Ok(self.resolve(v)),
        }
    }

    /// `v`'s bits as type `ty` ([`MirCastKind::Word`], through `i64`
    /// where no direct cast exists).
    pub fn ins_word_as(&mut self, v: ValueId, ty: MirTy) -> Result<ValueId, MirError> {
        let from = self.resolve_ty(v);
        if from == ty {
            return Ok(self.resolve(v));
        }
        if MirCastKind::Word.allows(from, ty) {
            return self.ins_cast(MirCastKind::Word, ty, v);
        }
        if MirCastKind::Word.allows(from, MirTy::I64) && MirCastKind::Word.allows(MirTy::I64, ty) {
            let w = self.ins_cast(MirCastKind::Word, MirTy::I64, v)?;
            return self.ins_cast(MirCastKind::Word, ty, w);
        }
        Err(MirError::msg(format!("word {from} as {ty}")))
    }

    /// String `==` / `!=` by content ([`MirInst::StrEq`]).
    pub fn ins_str_eq(&mut self, lhs: ValueId, rhs: ValueId, ne: bool) -> Result<ValueId, MirError> {
        self.ins_eq_by_content(lhs, rhs, ne, false)
    }

    /// `==` / `!=` of two words of static type `string`
    /// ([`MirInst::StrEq`] with `strings` set).
    pub fn ins_string_eq(&mut self, lhs: ValueId, rhs: ValueId, ne: bool) -> Result<ValueId, MirError> {
        self.ins_eq_by_content(lhs, rhs, ne, true)
    }

    fn ins_eq_by_content(&mut self, lhs: ValueId, rhs: ValueId, ne: bool, strings: bool) -> Result<ValueId, MirError> {
        let (lt, rt) = (self.resolve_ty(lhs), self.resolve_ty(rhs));
        if lt != MirTy::HeapRef || rt != MirTy::HeapRef {
            return Err(MirError::msg(format!("StrEq types {lt} vs {rt}")));
        }
        let dest = self.alloc(MirTy::Bool);
        self.push(MirInst::StrEq {
            dest,
            lhs: self.resolve(lhs),
            rhs: self.resolve(rhs),
            ne,
            strings,
        })?;
        Ok(dest)
    }

    pub fn branch(
        &mut self,
        cond: ValueId,
        taken: BlockId,
        not_taken: BlockId,
    ) -> Result<(), MirError> {
        if self.resolve_ty(cond) != MirTy::Bool {
            return Err(MirError::msg("branch cond must be bool"));
        }
        let src = self.cur()?;
        self.add_edge(src, taken);
        self.add_edge(src, not_taken);
        self.set_term(Terminator::Br {
            cond: self.resolve(cond),
            taken,
            not_taken,
        })
    }

    pub fn ret(&mut self, value: Option<ValueId>) -> Result<(), MirError> {
        let lo = value.map(|v| self.resolve(v));
        if let Some(v) = lo {
            let v_ty = self.resolve_ty(v);
            let ty = self.func.ret_ty.map_or(v_ty, |rt| {
                // `Ok(p)` / `Err(p | 1)` returns join into the niche word.
                if rt.is_heap_word() && v_ty.is_heap_word() { rt.join(v_ty) } else { rt }
            });
            self.func.ret_ty = Some(ty);
            if ty.is_heap_word() {
                self.func.ret_layout = ty.layout();
            }
        }
        self.set_term(Terminator::Return { lo, hi: None, more: Vec::new() })
    }

    pub fn ret_pair(&mut self, lo: ValueId, hi: ValueId) -> Result<(), MirError> {
        self.ret_words(lo, hi, &[])
    }

    /// A return of `2 + more.len()` words to direct calls: [`Self::ret_pair`]
    /// plus words 3.. (`Terminator::Return::more`, typed on
    /// `MirFunc::ret_more_tys`).
    pub fn ret_words(&mut self, lo: ValueId, hi: ValueId, more: &[ValueId]) -> Result<(), MirError> {
        if more.len() > super::MAX_CALL_RET_MORE {
            return Err(MirError::msg(format!("return of {} words", 2 + more.len())));
        }
        let lo = self.resolve(lo);
        let hi = self.resolve(hi);
        let more: Vec<ValueId> = more.iter().map(|&v| self.resolve(v)).collect();
        self.func.ret_ty = Some(self.func.ret_ty.unwrap_or_else(|| self.resolve_ty(lo)));
        self.func.ret_hi_ty = Some(self.func.ret_hi_ty.unwrap_or_else(|| self.resolve_ty(hi)));
        if self.func.ret_more_tys.is_empty() {
            self.func.ret_more_tys = more.iter().map(|&v| self.resolve_ty(v)).collect();
        }
        self.func.ret_layout = crate::layout::MirLayout::TwoSlot;
        self.set_term(Terminator::Return {
            lo: Some(lo),
            hi: Some(hi),
            more,
        })
    }

    pub fn finish(mut self) -> Result<MirFunc, MirError> {
        self.seal_all();
        self.remove_merged_phis();
        self.rewrite_subst();
        self.finished = true;
        self.func.debug_slots = self.snapshot_debug_slots();
        let bound: HashSet<ValueId> = self.bound.iter().map(|&(_, v)| v).chain(self.var_phis.iter().copied()).map(|v| self.resolve(v)).collect();
        self.func.bound_words = bound;
        let mut binds: Vec<(LocalId, ValueId)> = self
            .bound
            .iter()
            .chain(&self.unbound)
            .chain(&self.phi_locals)
            .map(|&(l, v)| (l, self.resolve(v)))
            .collect();
        binds.sort_unstable_by_key(|&(l, v)| (l.0, v.0));
        binds.dedup();
        self.func.local_binds = binds;
        self.func.verify().map_err(MirError::msg)?;
        Ok(self.func)
    }

    fn snapshot_debug_slots(&self) -> rustc_hash::FxHashMap<LocalId, ValueId> {
        let mut out = rustc_hash::FxHashMap::default();
        let ret_blocks: Vec<BlockId> = self
            .func
            .blocks
            .iter()
            .filter(|b| matches!(b.term, Some(Terminator::Return { .. })))
            .map(|b| b.id)
            .collect();
        let prefer = if ret_blocks.is_empty() {
            vec![self.func.entry]
        } else {
            ret_blocks
        };
        for b in prefer {
            if let Some(env) = self.current_def.get(b.index()) {
                for (&local, &val) in env {
                    out.insert(local, self.resolve(val));
                }
            }
        }
        for env in &self.current_def {
            for (&local, &val) in env {
                out.entry(local).or_insert_with(|| self.resolve(val));
            }
        }
        out
    }

    fn cur(&self) -> Result<BlockId, MirError> {
        self.current
            .ok_or_else(|| MirError::msg("no current block"))
    }

    fn alloc(&mut self, ty: MirTy) -> ValueId {
        let id = ValueId(self.func.types.len() as u32);
        self.func.types.push(ty);
        id
    }

    fn push(&mut self, inst: MirInst) -> Result<(), MirError> {
        let b = self.cur()?;
        let dest = inst.dest();
        let dest_more = match &inst {
            MirInst::Call { dest_more, .. } | MirInst::LaneIndex { dest_more, .. } => dest_more.clone(),
            _ => Vec::new(),
        };
        let dest_hi = match inst {
            MirInst::Call {
                dest_hi: Some(h), ..
            }
            | MirInst::HostInvoke { dest_hi: Some(h), .. }
            | MirInst::LaneIndex { dest_hi: h, .. }
            | MirInst::CallIndirect { pair: Some((h, _)), .. } => Some(h),
            _ => None,
        };
        let block = self.func.block_mut(b);
        if block.term.is_some() {
            return Err(MirError::msg(format!("{b} already terminated")));
        }
        if inst.is_phi() {
            let i = block
                .insts
                .iter()
                .position(|x| !x.is_phi())
                .unwrap_or(block.insts.len());
            block.insts.insert(i, inst);
        } else {
            block.insts.push(inst);
        }
        self.func.value_locs.insert(dest, self.pending_loc);
        if let Some(h) = dest_hi {
            self.func.value_locs.insert(h, self.pending_loc);
        }
        for w in dest_more {
            self.func.value_locs.insert(w, self.pending_loc);
        }
        Ok(())
    }

    fn set_term(&mut self, term: Terminator) -> Result<(), MirError> {
        let b = self.cur()?;
        let block = self.func.block_mut(b);
        if block.term.is_some() {
            return Err(MirError::msg(format!("{b} already terminated")));
        }
        block.term = Some(term);
        self.func.term_locs.insert(b, self.pending_loc);
        Ok(())
    }

    fn add_edge(&mut self, src: BlockId, dest: BlockId) {
        let preds = &mut self.preds[dest.index()];
        if !preds.contains(&src) {
            preds.push(src);
        }
    }

    fn write_variable(&mut self, local: LocalId, block: BlockId, val: ValueId) {
        self.current_def[block.index()].insert(local, val);
    }

    fn read_variable(&mut self, local: LocalId, ty: MirTy, block: BlockId) -> ValueId {
        if let Some(&v) = self.current_def[block.index()].get(&local) {
            return self.resolve(v);
        }
        self.read_variable_recursive(local, ty, block)
    }

    fn read_variable_recursive(&mut self, local: LocalId, ty: MirTy, block: BlockId) -> ValueId {
        if !self.sealed[block.index()] {
            let phi = self.make_phi(local, block, ty);
            self.incomplete_phis[block.index()].push((local, phi));
            self.write_variable(local, block, phi);
            return phi;
        }
        match self.preds[block.index()].len() {
            0 => {
                // Live-in: treat as a parameter of this fragment.
                let v = self.alloc(ty);
                if !self.func.params.contains(&v) {
                    self.func.params.push(v);
                }
                self.write_variable(local, block, v);
                v
            }
            1 => {
                let pred = self.preds[block.index()][0];
                let v = self.read_variable(local, ty, pred);
                self.write_variable(local, block, v);
                v
            }
            _ => {
                let phi = self.make_phi(local, block, ty);
                self.write_variable(local, block, phi);
                self.add_phi_operands(local, phi, block);
                self.resolve(phi)
            }
        }
    }

    fn make_phi(&mut self, local: LocalId, block: BlockId, ty: MirTy) -> ValueId {
        let dest = self.alloc(ty);
        self.var_phis.insert(dest);
        self.phi_locals.push((local, dest));
        let inst = MirInst::Phi {
            dest,
            ty,
            args: Vec::new(),
        };
        let b = self.func.block_mut(block);
        let i = b
            .insts
            .iter()
            .position(|x| !x.is_phi())
            .unwrap_or(b.insts.len());
        b.insts.insert(i, inst);
        dest
    }

    fn add_phi_operands(&mut self, local: LocalId, phi: ValueId, block: BlockId) {
        let ty = self.func.ty(phi);
        let preds = self.preds[block.index()].clone();
        let mut args = Vec::new();
        for pred in preds {
            let v = self.read_variable(local, ty, pred);
            args.push((pred, self.resolve(v)));
        }
        args.sort_by_key(|(b, _)| *b);
        // A φ of an `i64` local that merges a maybe-object word is one.
        let ty = if ty == MirTy::I64 && args.iter().any(|&(_, v)| self.func.ty(v) == MirTy::MaybeObj) {
            self.func.types[phi.index()] = MirTy::MaybeObj;
            MirTy::MaybeObj
        } else {
            ty
        };
        if let Some(inst) = self
            .func
            .block_mut(block)
            .insts
            .iter_mut()
            .find(|i| i.dest() == phi)
            && let MirInst::Phi { args: slot, ty: phi_ty, .. } = inst {
                *slot = args;
                *phi_ty = ty;
            }
        self.try_remove_trivial_phi(phi, block);
    }

    /// A φ sealed while an operand was still an incomplete φ keeps that
    /// operand after it folds away, so it can end up merging one value
    /// from every pred (#1162: the scrutinee of an `else if let`). Fold
    /// those. A loop φ that only merges itself with an entry value stays:
    /// heap updates in the loop are carried through it.
    fn remove_merged_phis(&mut self) {
        loop {
            let mut folded = false;
            for bi in 0..self.func.blocks.len() {
                let block = self.func.blocks[bi].id;
                let merged: Vec<(ValueId, ValueId)> = self.func.blocks[bi]
                    .insts
                    .iter()
                    .filter_map(|i| match i {
                        MirInst::Phi { dest, args, .. } if self.var_phis.contains(dest) && args.len() > 1 => {
                            let first = self.resolve(args[0].1);
                            (first != *dest && args.iter().all(|&(_, v)| self.resolve(v) == first)).then_some((*dest, first))
                        }
                        _ => None,
                    })
                    .collect();
                for (phi, same) in merged {
                    self.subst.insert(phi, same);
                    self.func.block_mut(block).insts.retain(|i| i.dest() != phi);
                    folded = true;
                }
            }
            if !folded {
                return;
            }
        }
    }

    fn try_remove_trivial_phi(&mut self, phi: ValueId, block: BlockId) {
        let Some(MirInst::Phi { args, .. }) = self
            .func
            .block(block)
            .insts
            .iter()
            .find(|i| i.dest() == phi)
            .cloned()
        else {
            return;
        };
        let mut same: Option<ValueId> = None;
        for (_, v) in args {
            let v = self.resolve(v);
            if v == phi {
                continue;
            }
            if let Some(s) = same {
                if s != v {
                    return;
                }
            } else {
                same = Some(v);
            }
        }
        let Some(same) = same else {
            return;
        };
        self.subst.insert(phi, same);
        self.func.block_mut(block).insts.retain(|i| i.dest() != phi);
    }

    fn resolve(&self, mut v: ValueId) -> ValueId {
        while let Some(&n) = self.subst.get(&v) {
            if n == v {
                break;
            }
            v = n;
        }
        v
    }

    /// SSA type of `v` after φ / copy substitution.
    pub fn value_ty(&self, v: ValueId) -> MirTy {
        self.resolve_ty(v)
    }

    /// `v`'s type as the builder checks and derives types: a
    /// [`MirTy::MaybeObj`] word is the `i64` it stands for
    /// ([`MirTy::word_class`]).
    fn resolve_ty(&self, v: ValueId) -> MirTy {
        self.func.ty(self.resolve(v)).word_class()
    }

    fn rewrite_subst(&mut self) {
        if self.subst.is_empty() {
            return;
        }
        let subst = self.subst.clone();
        let map = |v: ValueId| {
            let mut cur = v;
            while let Some(&n) = subst.get(&cur) {
                if n == cur {
                    break;
                }
                cur = n;
            }
            cur
        };
        for block in &mut self.func.blocks {
            for inst in &mut block.insts {
                inst.rewrite_values(map);
            }
            if let Some(term) = &mut block.term {
                term.rewrite_values(map);
            }
        }
        for p in &mut self.func.params {
            *p = map(*p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_join_arm_does_not_make_the_whole_payload_scalar() {
        let mut b = MirBuilder::new("join");
        b.allow_host_edges = true;
        let handle = b.add_param(MirTy::HeapRef).unwrap();
        let join = common::host_native_id("thread_join").unwrap() as u16;
        let (payload, tag) = b.ins_host_invoke_pair(join, vec![handle], MirTy::I64).unwrap();
        b.mark_maybe_obj(payload);
        // Reading the Ok binding as an int reuses the raw payload SSA word.
        b.mark_scalar_word(payload);
        b.mark_scalar_word(tag);
        assert!(!b.func().scalar_words.contains(&payload));
        assert!(b.func().scalar_words.contains(&tag));
    }

    #[test]
    fn heap_eq_is_dense_only_against_an_int_constant() {
        let mut b = MirBuilder::new("heap_eq");
        let x = b.add_param(MirTy::HeapRef).unwrap();
        let y = b.add_param(MirTy::HeapRef).unwrap();
        let w = b.add_param(MirTy::I64).unwrap();
        // Two heap words (or a heap word and an unknown i64) need the runtime's
        // structural EQ: strings by content, arrays element-wise.
        assert!(b.ins_cmp(MirCmpOp::Eq, x, y).is_err());
        assert!(b.ins_cmp(MirCmpOp::Ne, w, x).is_err());
        let zero = b.ins_const(MirConst::I64(0)).unwrap();
        assert!(b.ins_cmp(MirCmpOp::Eq, x, zero).is_ok());
        assert!(b.ins_cmp(MirCmpOp::Ne, zero, y).is_ok());
    }

    #[test]
    fn builder_smoke_diamond() {
        let mut b = MirBuilder::new("diamond");
        let x = b.add_param(MirTy::I64).unwrap();
        b.def_local(LocalId(0), x).unwrap();
        let entry = b.entry();
        let then_b = b.create_block();
        let else_b = b.create_block();
        let join = b.create_block();

        b.switch_to_block(entry);
        let zero = b.ins_const(MirConst::I64(0)).unwrap();
        let c = b.ins_cmp(MirCmpOp::Lt, x, zero).unwrap();
        b.branch(c, then_b, else_b).unwrap();

        b.switch_to_block(then_b);
        let one = b.ins_const(MirConst::I64(1)).unwrap();
        b.def_local(LocalId(0), one).unwrap();
        b.jump(join).unwrap();

        b.switch_to_block(else_b);
        let two = b.ins_const(MirConst::I64(2)).unwrap();
        b.def_local(LocalId(0), two).unwrap();
        b.jump(join).unwrap();

        b.switch_to_block(join);
        let y = b.use_local(LocalId(0), MirTy::I64).unwrap();
        b.ret(Some(y)).unwrap();

        let f = b.finish().unwrap();
        assert!(
            f.block(join)
                .insts
                .iter()
                .any(|i| matches!(i, MirInst::Phi { .. })),
            "join must have a phi: {f:?}"
        );
        f.verify().unwrap();
    }

    #[test]
    fn array_push_loop_survives_trivial_phi() {
        use crate::mir::inst::{MirAllocKind, MirBinOp, MirCmpOp, MirConst, MirGcKind};
        let mut b = MirBuilder::new("grow");
        let n = b.add_param(MirTy::I64).unwrap();
        b.def_local(LocalId(0), n).unwrap();
        let empty = b.ins_alloc(MirAllocKind::Array, Vec::new()).unwrap();
        let g0 = b
            .ins_gc_barrier(MirGcKind::Safepoint, empty)
            .unwrap();
        b.def_local(LocalId(1), g0).unwrap();
        let i0 = b.ins_const(MirConst::I64(0)).unwrap();
        b.def_local(LocalId(2), i0).unwrap();
        let header = b.create_block();
        let body = b.create_block();
        let exit = b.create_block();
        b.jump(header).unwrap();

        b.switch_to_block(header);
        let i = b.use_local(LocalId(2), MirTy::I64).unwrap();
        let c = b.ins_cmp(MirCmpOp::Lt, i, n).unwrap();
        b.branch(c, body, exit).unwrap();

        b.switch_to_block(body);
        let xs = b.use_local(LocalId(1), MirTy::HeapRef).unwrap();
        let one = b.ins_const(MirConst::I64(1)).unwrap();
        let grown = b.ins_array_push(xs, one).unwrap();
        let g = b
            .ins_gc_barrier(MirGcKind::Safepoint, grown)
            .unwrap();
        b.def_local(LocalId(1), g).unwrap();
        let i1 = b.ins_binop(MirBinOp::Add, i, one).unwrap();
        b.def_local(LocalId(2), i1).unwrap();
        b.jump(header).unwrap();

        b.switch_to_block(exit);
        let out = b.use_local(LocalId(1), MirTy::HeapRef).unwrap();
        b.ret(Some(out)).unwrap();

        let f = b.finish().unwrap();
        f.verify().unwrap();
    }

    #[test]
    fn refuses_class_shaped_value_param() {
        let mut b = MirBuilder::new("no_class");
        assert!(b.add_param(MirTy::Value).is_err());
    }

    #[test]
    fn accepts_heapref_and_niche_params() {
        for ty in [MirTy::HeapRef, MirTy::NicheOpt, MirTy::NicheRes] {
            let mut b = MirBuilder::new("href");
            let p = b.add_param(ty).unwrap();
            b.ret(Some(p)).unwrap();
            let f = b.finish().unwrap();
            assert_eq!(f.ty(p), ty);
            assert_eq!(f.ret_ty, Some(ty));
            assert_eq!(f.ret_layout, ty.layout());
        }
    }

    #[test]
    fn alloc_then_safepoint_is_heapref() {
        use crate::mir::inst::{MirAllocKind, MirGcKind};
        let mut b = MirBuilder::new("mk");
        let n = b.ins_const(MirConst::I64(1)).unwrap();
        let a = b.ins_alloc(MirAllocKind::Array, vec![n]).unwrap();
        let g = b.ins_gc_barrier(MirGcKind::Safepoint, a).unwrap();
        b.ret(Some(g)).unwrap();
        let f = b.finish().unwrap();
        assert_eq!(f.ty(a), MirTy::HeapRef);
        assert_eq!(f.ty(g), MirTy::HeapRef);
        assert!(f.blocks.iter().any(|bl| {
            bl.insts
                .iter()
                .any(|i| matches!(i, MirInst::Alloc { .. }) && i.is_gc_edge())
        }));
        assert!(f.has_gc_edge());
    }

    /// A generic host word (`i64`, e.g. `to_bytes`) may feed a dense callee's
    /// heap param; a heap value never feeds an `i64` one.
    #[test]
    fn call_accepts_host_word_for_heap_param_only() {
        let mut b = MirBuilder::new("word");
        let word = b.add_param(MirTy::I64).unwrap();
        let heap = b.add_param(MirTy::HeapRef).unwrap();
        let abi = |p| crate::layout::CallAbi {
            params: vec![p],
            ret: MirTy::I64,
            ret_hi: None,
        };
        assert!(b.ins_call(crate::bodies::Label(9), vec![word], &abi(MirTy::HeapRef)).is_ok());
        assert!(b.ins_call(crate::bodies::Label(9), vec![heap], &abi(MirTy::I64)).is_err());
    }
}

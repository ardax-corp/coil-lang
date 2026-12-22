//! Recognize unpack / operate / pack expressions by data flow. No trust
//! in function names or archive provenance. Each scalar expression must
//! participate in the result, including every mask and shift.
use super::*;
use cranelift_codegen::ir::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Op {
    Add,
    Sub,
    Mul,
    Eq,
    Lt,
    Ult,
    Shuffle([u8; 16]),
}

struct Pattern<'a> {
    defs: HashMap<ValueId, &'a MirInst>,
    used: HashSet<ValueId>,
    width: usize,
    args: &'a [ValueId],
}

impl<'a> Pattern<'a> {
    fn new(f: &'a MirFunc) -> Self {
        Self { defs: f.blocks[0].insts.iter().map(|i| (i.dest(), i)).collect(), used: HashSet::default(), width: 0, args: &f.params }
    }

    fn def(&mut self, v: ValueId) -> Option<&'a MirInst> {
        let inst = *self.defs.get(&v)?;
        self.used.insert(v);
        Some(inst)
    }

    fn bin(&mut self, v: ValueId, want: MirBinOp) -> Option<(ValueId, ValueId)> {
        let MirInst::Bin { op, ty: MirTy::I64, lhs, rhs, .. } = self.def(v)? else {
            return None;
        };
        (*op == want).then_some((*lhs, *rhs))
    }

    fn immediate(&mut self, v: ValueId, op: MirBinOp, n: i64) -> Option<ValueId> {
        let (lhs, rhs) = self.bin(v, op)?;
        matches!(self.def(rhs)?, MirInst::Const {c: MirConst::I64(x), ..} if *x == n).then_some(lhs)
    }

    // Peel a left-associated chain of ORs or adds from right to left.
    fn chain(&mut self, mut v: ValueId, op: MirBinOp, n: usize) -> Option<Vec<ValueId>> {
        let mut lanes = vec![v; n];
        for i in (1..n).rev() {
            (v, lanes[i]) = self.bin(v, op)?;
        }
        lanes[0] = v;
        Some(lanes)
    }

    fn unpack_result(&mut self, v: ValueId) -> Option<Vec<ValueId>> {
        let w = self.width;
        let mut lanes = self.chain(v, MirBinOp::BitOr, 64 / w)?;
        for (i, x) in lanes.iter_mut().enumerate() {
            if i > 0 {
                *x = self.immediate(*x, MirBinOp::Shl, (i * w) as i64)?;
            }
            if w < 64 {
                *x = self.immediate(*x, MirBinOp::BitAnd, (1_i64 << w) - 1)?;
            }
        }
        Some(lanes)
    }

    // (word << k) >> (64 - width) sign extends one lane.
    fn source(&mut self, mut v: ValueId) -> Option<usize> {
        let w = self.width;
        let mut shift = 0;
        if w < 64 {
            v = self.immediate(v, MirBinOp::Shr, (64 - w) as i64)?;
            if let Some((word, k)) = self.bin(v, MirBinOp::Shl) {
                let MirInst::Const { c: MirConst::I64(n), .. } = self.def(k)? else {
                    return None;
                };
                shift = usize::try_from(*n).ok()?;
                if shift >= 64 || !shift.is_multiple_of(w) {
                    return None;
                }
                v = word;
            }
        }
        let word = self.args.iter().position(|&x| x == v)?;
        Some(word * (64 / w) + (64 - w - shift) / w)
    }

    fn consecutive(&mut self, index: ValueId, i: usize) -> Option<()> {
        let start = if i == 0 { index } else { self.immediate(index, MirBinOp::Add, i as i64)? };
        (start == self.args[1]).then_some(())
    }

    // Only the full 16 consecutive masked reads or writes qualify.
    // The guard checks both endpoints before touching packed storage.
    fn bytes(&mut self, insts: &[MirInst], lo: ValueId, hi: Option<ValueId>) -> Option<(ValueId, ValueId, bool)> {
        self.width = 8;
        let result = match (self.args, hi) {
            ([array, _], Some(hi)) => {
                let mut lanes = self.unpack_result(lo)?;
                lanes.extend(self.unpack_result(hi)?);
                for (i, x) in lanes.into_iter().enumerate() {
                    let MirInst::Index { array: a, index, .. } = self.def(x)? else {
                        return None;
                    };
                    if a != array {
                        return None;
                    }
                    self.consecutive(*index, i)?;
                }
                (lo, hi, false)
            }
            ([array, _, low, high], None) => {
                if !matches!(self.def(lo)?, MirInst::Const { c: MirConst::I64(0), .. }) {
                    return None;
                }
                let mut count = 0;
                for inst in insts.iter().filter(|x| matches!(x, MirInst::StoreIndex { .. })) {
                    let MirInst::StoreIndex { array: a, index, value, scalar: true, owned: None, .. } = inst else {
                        return None;
                    };
                    if a != array {
                        return None;
                    }
                    self.def(inst.dest())?;
                    let byte = self.immediate(*value, MirBinOp::BitAnd, 255)?;
                    let (word, shift) = if let Some((word, k)) = self.bin(byte, MirBinOp::Shr) {
                        let MirInst::Const { c: MirConst::I64(n), .. } = self.def(k)? else {
                            return None;
                        };
                        if !(1..64).contains(n) || n % 8 != 0 {
                            return None;
                        }
                        (word, *n as usize / 8)
                    } else {
                        (byte, 0)
                    };
                    let i = if word == *low {
                        shift
                    } else if word == *high {
                        8 + shift
                    } else {
                        return None;
                    };
                    self.consecutive(*index, i)?;
                    if i != count {
                        return None;
                    }
                    count += 1;
                }
                if count != 16 {
                    return None;
                }
                (*low, *high, true)
            }
            _ => return None,
        };
        (self.used.len() == self.defs.len()).then_some(result)
    }

    fn lane(&mut self, v: ValueId, i: usize) -> Option<Op> {
        let (op, mut a, mut b) = lane_op(self.def(v)?)?;
        let kind = match op {
            PairOp::Add => Op::Add,
            PairOp::Mul => Op::Mul,
            PairOp::Sub if matches!(self.defs.get(&a), Some(MirInst::Const { c: MirConst::I64(0), .. })) => {
                self.def(a)?;
                let MirInst::Cast { kind: MirCastKind::Word, to: MirTy::I64, src, .. } = self.def(b)? else {
                    return None;
                };
                let MirInst::Cmp { op, ty: MirTy::I64, lhs, rhs, .. } = self.def(*src)? else {
                    return None;
                };
                (a, b) = (*lhs, *rhs);
                match op {
                    MirCmpOp::Eq => Op::Eq,
                    MirCmpOp::Lt if matches!(self.defs.get(&a), Some(MirInst::Bin { op: MirBinOp::Xor, .. })) => {
                        // Complement the low w-1 bits of each sign-extended
                        // input and reverse operands for unsigned order.
                        let mask = i64::MAX >> (64 - self.width);
                        (a, b) = (self.immediate(b, MirBinOp::Xor, mask)?, self.immediate(a, MirBinOp::Xor, mask)?);
                        Op::Ult
                    }
                    MirCmpOp::Lt => Op::Lt,
                    _ => return None,
                }
            }
            PairOp::Sub => Op::Sub,
            _ => return None,
        };
        (self.source(a)? == i && self.source(b)? == i + 128 / self.width).then_some(kind)
    }

    fn pair(&mut self, lo: ValueId, hi: ValueId) -> Option<Op> {
        let mut lanes = self.unpack_result(lo)?;
        lanes.extend(self.unpack_result(hi)?);
        if self.source(lanes[0]).is_some() {
            let bytes = self.width / 8;
            let mut mask = [0; 16];
            for (i, v) in lanes.into_iter().enumerate() {
                let src = self.source(v)?;
                for j in 0..bytes {
                    mask[i * bytes + j] = (src * bytes + j) as u8;
                }
            }
            return Some(Op::Shuffle(mask));
        }
        let op = self.lane(lanes[0], 0)?;
        for (i, &v) in lanes.iter().enumerate().skip(1) {
            if self.lane(v, i)? != op {
                return None;
            }
        }
        Some(op)
    }
}

pub(super) fn pair(f: &MirFunc, lo: ValueId, hi: ValueId) -> Option<PairOp> {
    if !matches!(f.params.len(), 2 | 4) || f.ret_ty != Some(MirTy::I64) || f.blocks[0].insts.len() > 256 {
        return None;
    }
    let mut p = Pattern::new(f);
    for w in [64, 32, 16, 8] {
        p.width = w;
        p.used.clear();
        if let Some(op) = p.pair(lo, hi)
            && p.used.len() == p.defs.len()
        {
            return Some(PairOp::Packed(w, op));
        }
    }
    None
}

fn vector(w: usize) -> Type {
    match w {
        8 => types::I8X16,
        16 => types::I16X8,
        32 => types::I32X4,
        64 => types::I64X2,
        _ => unreachable!(),
    }
}

impl Lower<'_> {
    pub(super) fn supports_pair(&self, op: PairOp) -> bool {
        match op {
            PairOp::Packed(_, Op::Shuffle(_)) => self.byte_shuffle,
            PairOp::Packed(64, Op::Eq | Op::Lt | Op::Ult) => self.wide_compare,
            _ => true,
        }
    }

    pub(super) fn packed(&mut self, w: usize, op: Op, a: Value, b: Value) -> Value {
        let ty = vector(w);
        let (a, b) = (self.vcoerce(a, ty), self.vcoerce(b, ty));
        let result = match op {
            Op::Add => self.b.ins().iadd(a, b),
            Op::Sub => self.b.ins().isub(a, b),
            // x64 has no byte multiply. Multiply even and odd bytes
            // separately in halfwords, keeping the low byte of each.
            Op::Mul if w == 8 => {
                let (a, b) = (self.vcoerce(a, types::I16X8), self.vcoerce(b, types::I16X8));
                let mask = self.vsplat_i(0x00ff00ff00ff00ff);
                let mask = self.vcoerce(mask, types::I16X8);
                let x = self.b.ins().band(a, mask);
                let y = self.b.ins().band(b, mask);
                let even = self.b.ins().imul(x, y);
                let low = self.b.ins().band(even, mask);
                let x = self.b.ins().ushr_imm_u(a, 8);
                let y = self.b.ins().ushr_imm_u(b, 8);
                let odd = self.b.ins().imul(x, y);
                let high = self.b.ins().ishl_imm_u(odd, 8);
                self.b.ins().bor(low, high)
            }
            Op::Mul => self.b.ins().imul(a, b),
            Op::Eq => self.b.ins().icmp(IntCC::Equal, a, b),
            Op::Lt => self.b.ins().icmp(IntCC::SignedLessThan, a, b),
            Op::Ult => self.b.ins().icmp(IntCC::UnsignedLessThan, a, b),
            Op::Shuffle(mask) => {
                let (a, b) = (self.vcoerce(a, types::I8X16), self.vcoerce(b, types::I8X16));
                let imm = self.b.func.dfg.immediates.push(mask.as_slice().into());
                self.b.ins().shuffle(a, b, imm)
            }
        };
        self.vcoerce(result, types::I64X2)
    }
}

// Widen before every addition. Even the sum of all signed dword
// lanes fits in i64, so the scalar checked adds cannot overflow.
fn sum(f: &MirFunc) -> Option<(ValueId, usize)> {
    let [block] = f.blocks.as_slice() else {
        return None;
    };
    let Some(Terminator::Return { lo: Some(dest), hi: None, more }) = &block.term else {
        return None;
    };
    if !more.is_empty()
        || f.params.len() != 2
        || f.ret_ty != Some(MirTy::I64)
        || !f.params.iter().all(|&x| ty_of(f, x) == MirTy::I64)
        || f.cleanup.is_some()
        || !f.homes.is_empty()
        || is_generator(f)
        || !(6..=96).contains(&block.insts.len())
    {
        return None;
    }
    let mut p = Pattern::new(f);
    for w in [32, 16, 8] {
        p.width = w;
        p.used.clear();
        if let Some(lanes) = p.chain(*dest, MirBinOp::Add, 128 / w)
            && lanes.into_iter().enumerate().all(|(i, x)| p.source(x) == Some(i))
            && p.used.len() == p.defs.len()
        {
            return Some((*dest, w));
        }
    }
    None
}

impl Lower<'_> {
    pub(super) fn packed_sum(&mut self, f: &MirFunc) -> bool {
        let Some((dest, mut w)) = sum(f) else {
            return false;
        };
        let x = self.get(f, f.params[0]);
        let y = self.get(f, f.params[1]);
        let a = self.b.ins().scalar_to_vector(types::I64X2, x);
        let a = self.b.ins().insertlane(a, y, 1);
        let mut acc = self.vcoerce(a, vector(w));
        while w < 64 {
            let lo = self.b.ins().swiden_low(acc);
            let hi = self.b.ins().swiden_high(acc);
            acc = self.b.ins().iadd(lo, hi);
            w *= 2;
        }
        let x = self.b.ins().extractlane(acc, 0);
        let y = self.b.ins().extractlane(acc, 1);
        let result = self.b.ins().iadd(x, y);
        self.set(f, dest, result);
        true
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Access {
    pub(super) store: bool,
    bytes: bool,
    lane: MirTy,
}

impl Access {
    fn body(f: &MirFunc) -> Option<(Self, ValueId, ValueId, ValueId)> {
        let [block] = f.blocks.as_slice() else {
            return None;
        };
        if f.cleanup.is_some() || !f.homes.is_empty() || is_generator(f) {
            return None;
        }
        let [array, i, args @ ..] = f.params.as_slice() else {
            return None;
        };
        let Some(Terminator::Return { lo: Some(lo), hi, more }) = &block.term else {
            return None;
        };
        if !more.is_empty() || ty_of(f, *array) != MirTy::HeapRef || ty_of(f, *i) != MirTy::I64 {
            return None;
        }
        let bytes = (64..=160).contains(&block.insts.len());
        let (x, y, store) = if bytes {
            let result = Pattern::new(f).bytes(&block.insts, *lo, *hi)?;
            if ty_of(f, result.0) != MirTy::I64 || (result.2 && !array_slots().inline_view) {
                return None;
            }
            result
        } else {
            let [
                first,
                MirInst::Const { dest: one, c: MirConst::I64(1) },
                MirInst::Bin { dest: next, op: MirBinOp::Add, ty: MirTy::I64, lhs: index, rhs, .. },
                last,
                rest @ ..,
            ] = block.insts.as_slice()
            else {
                return None;
            };
            if one != rhs || index != i {
                return None;
            }
            match (first, last, rest, args) {
                (MirInst::Index { dest: x, array: a, index: j, .. }, MirInst::Index { dest: y, array: b, index: k, .. }, [], [])
                    if a == array && b == array && j == i && k == next && lo == x && *hi == Some(*y) =>
                {
                    (*x, *y, false)
                }
                (
                    MirInst::StoreIndex { array: a, index: j, value: x, scalar: true, owned: None, .. },
                    MirInst::StoreIndex { array: b, index: k, value: y, scalar: true, owned: None, .. },
                    [MirInst::Const { dest, c: MirConst::I64(0) }],
                    [u, v],
                ) if a == array && b == array && j == i && k == next && x == u && y == v && dest == lo && hi.is_none() => (*x, *y, true),
                _ => return None,
            }
        };
        let ty = ty_of(f, x);
        if ty != ty_of(f, y) || !matches!(ty, MirTy::I64 | MirTy::F64) {
            return None;
        }
        Some((Self { store, bytes, lane: ty }, *lo, x, y))
    }

    pub(super) fn recognize(f: &MirFunc) -> Option<Self> {
        let (op, _, x, y) = Self::body(f)?;
        let singles = single_values(f);
        (!singles.loads.contains_key(&x) && !singles.loads.contains_key(&y)).then_some(op)
    }

    // Only substitute the path for a valid range. Prove it does exactly
    // one recognized write, passing the parameters unchanged. Out-of-range
    // calls still run the original body, including its panic and cleanup.
    pub(super) fn checked_store(f: &MirFunc, writers: &HashMap<Label, Self>) -> Option<Self> {
        let [entry, check, write, _] = f.blocks.as_slice() else {
            return None;
        };
        let [array, index, _, _] = f.params.as_slice() else {
            return None;
        };
        if entry.id != f.entry || is_generator(f) {
            return None;
        }
        let [
            MirInst::Const { dest: zero, c: MirConst::I64(0) },
            MirInst::Cmp { dest: neg, op: MirCmpOp::Lt, ty: MirTy::I64, lhs: i, rhs: z },
            MirInst::Const { c: MirConst::Bool(true), .. },
        ] = entry.insts.as_slice()
        else {
            return None;
        };
        if i != index || z != zero || !matches!(entry.term, Some(Terminator::Br { cond, not_taken, .. }) if cond == *neg && not_taken == check.id) {
            return None;
        }
        let [
            MirInst::ArrayLen { dest: len, array: a },
            MirInst::Const { dest: count, c: MirConst::I64(width) },
            MirInst::Bin { dest: limit, op: MirBinOp::Sub, ty: MirTy::I64, lhs: n, rhs: k },
            MirInst::Cmp { dest: past, op: MirCmpOp::Gt, ty: MirTy::I64, lhs: j, rhs: end },
        ] = check.insts.as_slice()
        else {
            return None;
        };
        if a != array
            || n != len
            || k != count
            || j != index
            || end != limit
            || !matches!(check.term, Some(Terminator::Br { cond, not_taken, .. }) if cond == *past && not_taken == write.id)
        {
            return None;
        }
        let [MirInst::Call { target, args, dest_hi: None, dest_more, .. }, MirInst::Const { dest, c: MirConst::I64(0) }] = write.insts.as_slice() else {
            return None;
        };
        let op = *writers.get(target)?;
        (op.store
            && *width == if op.bytes { 16 } else { 2 }
            && args == &f.params
            && dest_more.is_empty()
            && matches!(&write.term, Some(Terminator::Return { lo: Some(ret), hi: None, more }) if ret == dest && more.is_empty()))
        .then_some(op)
    }

    pub(super) fn accepts(self, f: &MirFunc, args: &[ValueId], dest: ValueId, hi: Option<ValueId>) -> bool {
        let [array, index, rest @ ..] = args else {
            return false;
        };
        ty_of(f, *array) == MirTy::HeapRef
            && ty_of(f, *index) == MirTy::I64
            && if self.store {
                hi.is_none() && ty_of(f, dest) == MirTy::I64 && rest.len() == 2 && rest.iter().all(|&x| ty_of(f, x) == self.lane)
            } else {
                rest.is_empty() && ty_of(f, dest) == self.lane && hi.is_some_and(|x| ty_of(f, x) == self.lane)
            }
    }
}

impl Lower<'_> {
    pub(super) fn pair_memory(&mut self, f: &MirFunc) -> Option<Block> {
        let (access, lo, x, y) = Access::body(f)?;
        if self.is_pad || !self.views.contains_key(&f.params[0]) || self.singles.loads.contains_key(&x) || self.singles.loads.contains_key(&y) {
            return None;
        }
        Some(self.emit_access(f, access, &f.params, lo, Some(y), false))
    }

    // Emit the fast path against the caller's cached view. Leave the builder
    // on the slow edge for either the original call or the checked MIR.
    pub(super) fn emit_access(&mut self, f: &MirFunc, access: Access, args: &[ValueId], lo: ValueId, hi: Option<ValueId>, at_call: bool) -> Block {
        let Access { bytes, lane: ty, .. } = access;
        let (array, i) = (&args[0], &args[1]);
        self.ensure_view(f, *array);
        let i = self.get(f, *i);
        let view = self.views[array];
        let n = self.b.use_var(if bytes { view.bytes } else { view.words });
        let j = self.b.ins().iadd_imm_s(i, if bytes { 15 } else { 1 });
        let first = self.b.ins().icmp(IntCC::UnsignedLessThan, i, n);
        let last = self.b.ins().icmp(IntCC::UnsignedLessThan, j, n);
        let fits = self.b.ins().band(first, last);
        let (fast, slow, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.ins().brif(fits, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        if let Some(v) = self.vector_access(f, access, args, lo) {
            if at_call {
                self.b.append_block_param(join, Self::vec_ty(cl_ty(ty)));
                self.b.ins().jump(join, &[v.into()]);
            } else {
                let a = self.b.ins().extractlane(v, 0);
                let b = self.b.ins().extractlane(v, 1);
                self.set(f, lo, a);
                self.set(f, hi.unwrap(), b);
                self.b.ins().jump(join, &[]);
            }
        } else {
            self.b.ins().jump(join, &[]);
        }
        self.b.set_cold_block(slow);
        self.b.switch_to_block(slow);
        join
    }
    pub(super) fn vector_access(&mut self, f: &MirFunc, access: Access, args: &[ValueId], lo: ValueId) -> Option<Value> {
        let Access { store, bytes, lane: ty } = access;
        let array = &args[0];
        let i = self.get(f, args[1]);
        let view = self.views[array];
        let addr = if bytes {
            // The read view proves the byte layout and range. As in
            // bytes_store_guard, derive the writable pointer from the array.
            let ptr = if store {
                let a = self.get(f, *array);
                self.b.ins().load(types::I64, MemFlagsData::trusted(), a, array_slots().bytes_ptr_at as i32)
            } else {
                self.b.use_var(view.ptr)
            };
            self.b.ins().iadd(ptr, i)
        } else {
            self.element(*array, i)
        };
        let flags = MemFlagsData::new().with_notrap();
        let vt = Self::vec_ty(cl_ty(ty));
        if store {
            let v = self.pair_value(f, args[2], args[3]);
            self.b.ins().store(flags, v, addr, 0);
            let zero = self.b.ins().iconst(types::I64, 0);
            self.set(f, lo, zero);
            None
        } else {
            Some(self.b.ins().load(vt, flags, addr, 0))
        }
    }

    // Keep a vector alongside consecutive float phis of a recurrent pair
    // operation. Only unconditional incoming edges use edge_phis on every
    // path. Scalar uses and exits still read the ordinary MIR variables.
    pub(super) fn declare_vector_phis(&mut self, f: &MirFunc, preds: &[Vec<BlockId>]) {
        for (header, latch) in back_edges(preds) {
            if header == f.entry
                || preds[header.index()].len() != 2
                || !preds[header.index()].iter().all(|&b| matches!(f.block(b).term, Some(Terminator::Jump { dest }) if dest == header))
            {
                continue;
            }
            let update = |inst: &MirInst| {
                let MirInst::Phi { dest, ty: MirTy::F64, args } = inst else { return None };
                if self.singles.vars.contains(dest) || args.iter().any(|(_, v)| ty_of(f, *v) != MirTy::F64 || self.singles.vars.contains(v)) {
                    return None;
                }
                Some((*dest, args.iter().find(|(b, _)| *b == latch)?.1))
            };
            for pair in f.block(header).insts.windows(2) {
                let (Some((lo, x)), Some((hi, y))) = (update(&pair[0]), update(&pair[1])) else { continue };
                if f.block(latch).insts.iter().any(|i| {
                    let MirInst::Call { dest, dest_hi: Some(second), dest_more, target, args } = i else { return false };
                    *dest == x
                        && *second == y
                        && dest_more.is_empty()
                        && args.as_chunks::<2>().0.contains(&[lo, hi])
                        && self
                            .by_label
                            .get(target)
                            .and_then(|i| self.plan.pair_ops.get(i))
                            .is_some_and(|op| matches!(op, PairOp::Float(_)) && op.accepts(f, args))
                }) {
                    self.vector_phis.insert((lo, hi), self.b.declare_var(types::F64X2));
                }
            }
        }
    }

    // A block loop checks its last lane (i + W - 1 < n) and advances
    // by W. The ordinary loop guard proves [start,n) fits every view.
    // Only non-allocating operations survive in the checked copy. No
    // resizing, unknown calls or intermediate polls can invalidate it.
    pub(super) fn block_loop(&self, f: &MirFunc, header: BlockId, latch: BlockId, bound: ValueId, last: ValueId, invariant: bool) -> Option<GuardLoop> {
        let h = f.block(header);
        let l = f.block(latch);
        let [prefix @ .., MirInst::Cmp { dest: cmp, .. }] = h.insts.as_slice() else { return None };
        let (prefix, bound_array) = match prefix {
            [rest @ .., MirInst::ArrayLen { dest, array }] if *dest == bound && f.params.contains(array) => (rest, Some(*array)),
            _ if invariant => (prefix, None),
            _ => return None,
        };
        let [phis @ .., MirInst::Bin { dest, op: MirBinOp::Add, ty: MirTy::I64, lhs: iv, rhs: offset }] = prefix else { return None };
        if *dest != last
            || !matches!(h.term, Some(Terminator::Br { cond, taken, .. }) if cond == *cmp && taken == latch)
            || !matches!(l.term, Some(Terminator::Jump { dest }) if dest == header)
            || !phis.iter().all(|i| matches!(i, MirInst::Phi { .. }))
        {
            return None;
        }
        let MirInst::Phi { args, .. } = phis.iter().find(|i| i.dest() == *iv)? else { return None };
        let step = args.iter().find(|(from, _)| *from == latch)?.1;
        let width = const_i64(f, *offset)?.checked_add(1)?;
        if !matches!(width, 2 | 16) {
            return None;
        }
        let mut arrays = Vec::new();
        let mut covered = HashSet::default();
        for inst in &l.insts {
            match inst {
                MirInst::Bin { dest, op: MirBinOp::Add, ty: MirTy::I64, lhs, rhs } if *dest == step && lhs == iv && const_i64(f, *rhs) == Some(width) => {}
                MirInst::Const { .. } if inst.dest() != step => {}
                MirInst::Call { target, args, dest, dest_hi, dest_more } if dest_more.is_empty() && *dest != step && *dest_hi != Some(step) => {
                    if let Some(&op) = self.plan.pair_access.get(target) {
                        if !op.accepts(f, args, *dest, *dest_hi)
                            || args[1] != *iv
                            || !f.params.contains(&args[0])
                            || !self.views.contains_key(&args[0])
                            || op.bytes != (width == 16)
                        {
                            return None;
                        }
                        let view = if op.bytes { GuardView::Bytes } else { GuardView::Words { store: op.store } };
                        arrays.push((args[0], view, vec![Affine { c: 1, k: 0, terms: vec![] }]));
                        covered.insert((args[0], *iv));
                    } else {
                        let op = *self.plan.pair_ops.get(self.by_label.get(target)?)?;
                        if dest_hi.is_none() || !self.supports_pair(op) || !op.accepts(f, args) {
                            return None;
                        }
                    }
                }
                _ => return None,
            }
        }
        if self.is_pad || arrays.is_empty() || bound_array.is_some_and(|a| !covered.contains(&(a, *iv))) || !l.insts.iter().any(|i| i.dest() == step) {
            return None;
        }
        Some(GuardLoop {
            header,
            body: HashSet::from_iter([header, latch]),
            iv: *iv,
            bound,
            arrays,
            covered,
            checks: HashMap::default(),
            bounds: vec![],
            terms: vec![],
            no_overflow: HashSet::from_iter([last, step]),
            packed: true,
            bound_array,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::native_mir::MirBlock;

    #[test]
    fn pair_reduction_checks_lane_order_shift_and_extra_work() {
        let v = ValueId;
        let mut f = MirFunc::new("sum");
        f.params = vec![v(0), v(1)];
        f.types = vec![MirTy::I64; 12];
        f.ret_ty = Some(MirTy::I64);
        let mut block = MirBlock::new(BlockId(0));
        let bin = |dest, op, lhs, rhs| MirInst::Bin { dest: v(dest), op, ty: MirTy::I64, lhs: v(lhs), rhs: v(rhs) };
        use MirBinOp::{Add, Shl, Shr};
        block.insts = vec![
            MirInst::Const { dest: v(2), c: MirConst::I64(32) },
            bin(3, Shl, 0, 2),
            bin(4, Shr, 3, 2),
            bin(5, Shr, 0, 2),
            bin(6, Shl, 1, 2),
            bin(7, Shr, 6, 2),
            bin(8, Shr, 1, 2),
            bin(9, Add, 4, 5),
            bin(10, Add, 9, 7),
            bin(11, Add, 10, 8),
        ];
        block.term = Some(Terminator::Return { lo: Some(v(11)), hi: None, more: vec![] });
        f.blocks = vec![block];
        assert_eq!(sum(&f), Some((v(11), 32)));
        f.blocks[0].insts[6] = bin(8, Shr, 0, 2);
        assert_eq!(sum(&f), None);
        f.blocks[0].insts[6] = bin(8, Shr, 1, 2);
        f.blocks[0].insts[0] = MirInst::Const { dest: v(2), c: MirConst::I64(31) };
        assert_eq!(sum(&f), None);
        f.blocks[0].insts[0] = MirInst::Const { dest: v(2), c: MirConst::I64(32) };
        f.types.push(MirTy::I64);
        // An unrelated checked add can trap even when its result is dead.
        f.blocks[0].insts.push(bin(12, Add, 0, 1));
        assert_eq!(sum(&f), None);
    }
}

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

    // Only complete word-pair and byte-block bodies. A view guarantees
    // unboxed contiguous storage. Any other representation, negative
    // index or short tail executes the original checked instructions.
    pub(super) fn pair_memory(&mut self, f: &MirFunc) -> Option<Block> {
        let [block] = f.blocks.as_slice() else {
            return None;
        };
        if self.is_pad || f.cleanup.is_some() || !f.homes.is_empty() || is_generator(f) {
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
        if ty != ty_of(f, y)
            || !matches!(ty, MirTy::I64 | MirTy::F64)
            || !self.views.contains_key(array)
            || self.singles.loads.contains_key(&x)
            || self.singles.loads.contains_key(&y)
        {
            return None;
        }
        self.ensure_view(f, *array);
        let i = self.get(f, *i);
        let view = self.views[array];
        // For stores the byte view returned by the generic helper is
        // read-only. Read the backing pointer from the array itself,
        // as in bytes_store_guard, after the write view notes the edit.
        let (ptr, n) = if bytes && store {
            let array = self.get(f, *array);
            let [_, p, _, len, _] = self.inline_view(array);
            (p, len)
        } else {
            (self.b.use_var(view.ptr), self.b.use_var(if bytes { view.bytes } else { view.words }))
        };
        let j = self.b.ins().iadd_imm_s(i, if bytes { 15 } else { 1 });
        let first = self.b.ins().icmp(IntCC::UnsignedLessThan, i, n);
        let last = self.b.ins().icmp(IntCC::UnsignedLessThan, j, n);
        let fits = self.b.ins().band(first, last);
        let (fast, slow, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.ins().brif(fits, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        let addr = if bytes { self.b.ins().iadd(ptr, i) } else { self.element(*array, i) };
        let flags = MemFlagsData::new().with_notrap();
        let vt = Self::vec_ty(cl_ty(ty));
        if store {
            let (a, b) = (self.get(f, x), self.get(f, y));
            let v = self.b.ins().scalar_to_vector(vt, a);
            let v = self.b.ins().insertlane(v, b, 1);
            self.b.ins().store(flags, v, addr, 0);
            let zero = self.b.ins().iconst(types::I64, 0);
            self.set(f, *lo, zero);
        } else {
            let v = self.b.ins().load(vt, flags, addr, 0);
            let a = self.b.ins().extractlane(v, 0);
            let b = self.b.ins().extractlane(v, 1);
            self.set(f, x, a);
            self.set(f, y, b);
        }
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(slow);
        Some(join)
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

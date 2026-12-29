//! WebAssembly binary encoding: LEB128 and the instructions the emitter uses.

pub fn uleb(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

pub fn sleb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
        out.push(if done { b } else { b | 0x80 });
        if done {
            return;
        }
    }
}

pub fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    uleb(out, body.len() as u64);
    out.extend_from_slice(body);
}

pub const I32: u8 = 0x7f;
pub const I64: u8 = 0x7e;
pub const F64: u8 = 0x7c;
pub const V128: u8 = 0x7b;

/// A block type with no parameters or results.
pub const EMPTY: u8 = 0x40;

/// One function body's instructions.
#[derive(Default)]
pub struct Code {
    pub b: Vec<u8>,
}

impl Code {
    fn op(&mut self, op: u8) -> &mut Self {
        self.b.push(op);
        self
    }

    fn op_u(&mut self, op: u8, v: u64) -> &mut Self {
        self.b.push(op);
        uleb(&mut self.b, v);
        self
    }

    pub fn unreachable(&mut self) -> &mut Self {
        self.op(0x00)
    }
    pub fn block(&mut self) -> &mut Self {
        self.op(0x02).op(EMPTY)
    }
    pub fn loop_(&mut self) -> &mut Self {
        self.op(0x03).op(EMPTY)
    }
    pub fn if_(&mut self) -> &mut Self {
        self.op(0x04).op(EMPTY)
    }
    /// `if` whose arms leave one value of type `t`.
    pub fn if_with(&mut self, t: u8) -> &mut Self {
        self.op(0x04).op(t)
    }
    pub fn else_(&mut self) -> &mut Self {
        self.op(0x05)
    }
    pub fn end(&mut self) -> &mut Self {
        self.op(0x0b)
    }
    pub fn br(&mut self, depth: u32) -> &mut Self {
        self.op_u(0x0c, u64::from(depth))
    }
    pub fn br_if(&mut self, depth: u32) -> &mut Self {
        self.op_u(0x0d, u64::from(depth))
    }
    /// `br_table`: branch to `labels[i]` for the `i32` on the stack, past
    /// them to `default`.
    pub fn br_table(&mut self, labels: &[u32], default: u32) -> &mut Self {
        self.b.push(0x0e);
        uleb(&mut self.b, labels.len() as u64);
        for &l in labels {
            uleb(&mut self.b, u64::from(l));
        }
        uleb(&mut self.b, u64::from(default));
        self
    }
    pub fn ret(&mut self) -> &mut Self {
        self.op(0x0f)
    }
    pub fn call(&mut self, f: u32) -> &mut Self {
        self.op_u(0x10, u64::from(f))
    }
    pub fn return_call(&mut self, f: u32) -> &mut Self {
        self.op_u(0x12, u64::from(f))
    }
    pub fn drop_(&mut self) -> &mut Self {
        self.op(0x1a)
    }
    pub fn local_get(&mut self, i: u32) -> &mut Self {
        self.op_u(0x20, u64::from(i))
    }
    pub fn local_set(&mut self, i: u32) -> &mut Self {
        self.op_u(0x21, u64::from(i))
    }
    pub fn local_tee(&mut self, i: u32) -> &mut Self {
        self.op_u(0x22, u64::from(i))
    }
    pub fn global_get(&mut self, i: u32) -> &mut Self {
        self.op_u(0x23, u64::from(i))
    }
    pub fn global_set(&mut self, i: u32) -> &mut Self {
        self.op_u(0x24, u64::from(i))
    }
    /// `i64.load` with alignment 8 at `offset`.
    pub fn i64_load(&mut self, offset: u32) -> &mut Self {
        self.op(0x29).op(3);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    /// `i32.load` with alignment 4 at `offset`.
    pub fn i32_load(&mut self, offset: u32) -> &mut Self {
        self.op(0x28).op(2);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    /// `i64.load` of 8 bytes that may sit anywhere (alignment 1).
    pub fn i64_load_unaligned(&mut self, offset: u32) -> &mut Self {
        self.op(0x29).op(0);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    pub fn i64_load8_u(&mut self, offset: u32) -> &mut Self {
        self.op(0x31).op(0);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    /// `i64.load16_u` with alignment 1.
    pub fn i64_load16_u(&mut self, offset: u32) -> &mut Self {
        self.op(0x33).op(0);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    /// `i64.load32_u` with alignment 1.
    pub fn i64_load32_u(&mut self, offset: u32) -> &mut Self {
        self.op(0x35).op(0);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    pub fn i32_load8_u(&mut self, offset: u32) -> &mut Self {
        self.op(0x2d).op(0);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    pub fn i32_store8(&mut self, offset: u32) -> &mut Self {
        self.op(0x3a).op(0);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    pub fn i32_store(&mut self, offset: u32) -> &mut Self {
        self.op(0x36).op(2);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    pub fn i64_store(&mut self, offset: u32) -> &mut Self {
        self.op(0x37).op(3);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    /// `f32.load` with alignment 4 at `offset`.
    pub fn f32_load(&mut self, offset: u32) -> &mut Self {
        self.op(0x2a).op(2);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    /// `f32.store` with alignment 4 at `offset`.
    pub fn f32_store(&mut self, offset: u32) -> &mut Self {
        self.op(0x38).op(2);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    /// `i64.store32` with alignment 1 at `offset`.
    pub fn i64_store32(&mut self, offset: u32) -> &mut Self {
        self.op(0x3e).op(0);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    /// `i64.store16` with alignment 1 at `offset`.
    pub fn i64_store16(&mut self, offset: u32) -> &mut Self {
        self.op(0x3d).op(0);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    /// `i64.store8` at `offset`.
    pub fn i64_store8(&mut self, offset: u32) -> &mut Self {
        self.op(0x3c).op(0);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    pub fn i32_const(&mut self, v: i32) -> &mut Self {
        self.b.push(0x41);
        sleb(&mut self.b, i64::from(v));
        self
    }
    pub fn i64_const(&mut self, v: i64) -> &mut Self {
        self.b.push(0x42);
        sleb(&mut self.b, v);
        self
    }
    pub fn i32_eqz(&mut self) -> &mut Self {
        self.op(0x45)
    }
    pub fn i32_add(&mut self) -> &mut Self {
        self.op(0x6a)
    }
    pub fn i32_sub(&mut self) -> &mut Self {
        self.op(0x6b)
    }
    pub fn i64_eqz(&mut self) -> &mut Self {
        self.op(0x50)
    }
    pub fn raw(&mut self, op: u8) -> &mut Self {
        self.op(op)
    }
    /// Size of memory 0 in 64 KiB pages.
    pub fn memory_size(&mut self) -> &mut Self {
        self.op(0x3f).op(0)
    }
    /// `memory.copy` in memory 0: `(dest, src, bytes)`.
    /// A full-width atomic instruction `op` (0xFE) on naturally aligned
    /// memory, `align` its log2.
    pub fn atomic(&mut self, op: u8, align: u8) -> &mut Self {
        self.raw(0xfe).raw(op).raw(align).raw(0)
    }

    /// Whether the product of locals `a` and `b` fits, as a word:
    /// a == 0, or (not -1 * MIN) and a * b / a == b.
    pub fn mul_fits(&mut self, a: u32, b: u32) -> &mut Self {
        self.local_get(a).i64_eqz().if_with(I64);
        self.i64_const(1);
        self.else_();
        self.local_get(a).i64_const(-1).raw(I64_EQ);
        self.local_get(b).i64_const(i64::MIN).raw(I64_EQ).raw(I32_AND).if_with(I64);
        self.i64_const(0);
        self.else_();
        self.local_get(a).local_get(b).raw(I64_MUL).local_get(a).raw(0x7f).local_get(b).raw(I64_EQ).raw(I64_EXTEND_I32_U);
        self.end().end()
    }

    pub fn memory_copy(&mut self) -> &mut Self {
        self.fc(10);
        self.b.extend_from_slice(&[0, 0]);
        self
    }
    /// A `0xfc`-prefixed instruction ([`TRUNC_SAT_F64_S_I64`] is one).
    pub fn fc(&mut self, sub: u32) -> &mut Self {
        self.b.push(0xfc);
        uleb(&mut self.b, u64::from(sub));
        self
    }
    /// A SIMD128 op (`0xfd` prefix) with no immediate.
    pub fn simd(&mut self, sub: u32) -> &mut Self {
        self.b.push(0xfd);
        uleb(&mut self.b, u64::from(sub));
        self
    }
    /// A SIMD128 load or store at `offset`, alignment 1.
    pub fn simd_mem(&mut self, sub: u32, offset: u32) -> &mut Self {
        self.simd(sub).op(0);
        uleb(&mut self.b, u64::from(offset));
        self
    }
    /// A SIMD128 lane op (`extract_lane`) of lane `lane`.
    pub fn simd_lane(&mut self, sub: u32, lane: u8) -> &mut Self {
        self.simd(sub).op(lane)
    }
    /// `v128.store64_lane` of lane `lane` at `offset`, alignment 1.
    pub fn v128_store64_lane(&mut self, offset: u32, lane: u8) -> &mut Self {
        self.simd_mem(simd::V128_STORE64_LANE, offset).op(lane)
    }
    /// `v128.const` of two `i64` lanes.
    pub fn v128_i64x2(&mut self, a: i64, b: i64) -> &mut Self {
        self.simd(simd::V128_CONST);
        self.b.extend_from_slice(&a.to_le_bytes());
        self.b.extend_from_slice(&b.to_le_bytes());
        self
    }
}

/// SIMD128 opcodes (after the `0xfd` prefix).
pub mod simd {
    pub const V128_LOAD: u32 = 0x00;
    pub const V128_STORE: u32 = 0x0b;
    pub const V128_CONST: u32 = 0x0c;
    pub const I64X2_SPLAT: u32 = 0x12;
    pub const I64X2_EXTRACT_LANE: u32 = 0x1d;
    pub const F64X2_EQ: u32 = 0x47;
    pub const V128_AND: u32 = 0x4e;
    pub const V128_OR: u32 = 0x50;
    pub const V128_XOR: u32 = 0x51;
    pub const V128_BITSELECT: u32 = 0x52;
    pub const V128_ANY_TRUE: u32 = 0x53;
    pub const V128_STORE64_LANE: u32 = 0x5b;
    pub const V128_LOAD64_ZERO: u32 = 0x5d;
    pub const F32X4_DEMOTE_F64X2_ZERO: u32 = 0x5e;
    pub const F64X2_PROMOTE_LOW_F32X4: u32 = 0x5f;
    pub const I64X2_NEG: u32 = 0xc1;
    pub const I64X2_BITMASK: u32 = 0xc4;
    pub const I64X2_SHR_U: u32 = 0xcd;
    pub const I64X2_ADD: u32 = 0xce;
    pub const I64X2_SUB: u32 = 0xd1;
    /// `i64x2.eq`; `ne`, `lt_s`, `gt_s`, `le_s`, `ge_s` follow.
    pub const I64X2_EQ: u32 = 0xd6;
    pub const I64X2_NE: u32 = 0xd7;
    pub const F64X2_NEG: u32 = 0xed;
    pub const F64X2_ADD: u32 = 0xf0;
    pub const F64X2_SUB: u32 = 0xf1;
    pub const F64X2_MUL: u32 = 0xf2;
    pub const F64X2_DIV: u32 = 0xf3;
}

/// A function type: parameter and result value types.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct FuncType {
    pub params: Vec<u8>,
    pub results: Vec<u8>,
}

// Opcodes used through `Code::raw`.
pub const I32_EQ: u8 = 0x46;
pub const I32_NE: u8 = 0x47;
/// Atomic instructions, after 0xFE.
pub const ATOMIC_NOTIFY: u8 = 0x00;
pub const ATOMIC_WAIT32: u8 = 0x01;
pub const ATOMIC_LOAD64: u8 = 0x11;
pub const ATOMIC_ADD64: u8 = 0x1f;
pub const ATOMIC_CAS32: u8 = 0x48;
pub const ATOMIC_CAS64: u8 = 0x49;

pub const I32_LT_S: u8 = 0x48;
pub const I32_LT_U: u8 = 0x49;
pub const I32_GE_U: u8 = 0x4f;
pub const I32_LE_U: u8 = 0x4d;
pub const I32_ADD: u8 = 0x6a;
pub const I32_AND: u8 = 0x71;
pub const I32_OR: u8 = 0x72;
pub const I32_MUL: u8 = 0x6c;
pub const I32_SHL: u8 = 0x74;
pub const I32_SHR_U: u8 = 0x76;
pub const I64_EQ: u8 = 0x51;
pub const I64_NE: u8 = 0x52;
pub const I64_LT_S: u8 = 0x53;
pub const I64_LT_U: u8 = 0x54;
pub const I64_GT_S: u8 = 0x55;
pub const I64_GT_U: u8 = 0x56;
pub const I64_LE_S: u8 = 0x57;
pub const I64_LE_U: u8 = 0x58;
pub const I64_GE_S: u8 = 0x59;
pub const I64_GE_U: u8 = 0x5a;
pub const F64_EQ: u8 = 0x61;
pub const F64_NE: u8 = 0x62;
pub const F64_LT: u8 = 0x63;
pub const F64_GT: u8 = 0x64;
pub const F64_LE: u8 = 0x65;
pub const F64_GE: u8 = 0x66;
pub const I64_ADD: u8 = 0x7c;
pub const I64_SUB: u8 = 0x7d;
pub const I64_AND: u8 = 0x83;
pub const I64_OR: u8 = 0x84;
pub const I64_XOR: u8 = 0x85;
pub const F64_NEG: u8 = 0x9a;
pub const F64_SQRT: u8 = 0x9f;
pub const F64_ADD: u8 = 0xa0;
pub const F64_SUB: u8 = 0xa1;
pub const F64_MUL: u8 = 0xa2;
pub const F64_DIV: u8 = 0xa3;
pub const I32_WRAP_I64: u8 = 0xa7;
pub const I64_EXTEND_I32_U: u8 = 0xad;
pub const I64_SHL: u8 = 0x86;
pub const I64_SHR_U: u8 = 0x88;
pub const I64_ROTL: u8 = 0x89;
pub const I64_MUL: u8 = 0x7e;
pub const SELECT: u8 = 0x1b;
pub const F32_DEMOTE_F64: u8 = 0xb6;
pub const F64_CONVERT_I64_S: u8 = 0xb9;
pub const F64_PROMOTE_F32: u8 = 0xbb;
pub const I64_REINTERPRET_F64: u8 = 0xbd;
pub const F64_REINTERPRET_I64: u8 = 0xbf;
pub const TRUNC_SAT_F64_S_I64: u32 = 6;

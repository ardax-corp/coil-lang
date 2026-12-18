//! Packed linear-algebra kernels invoked via `HostInvoke`.
//!
//! Kept off the `Instruction` enum so fib/scalar dispatch matches `main`
//! (Approach A originally appended four opcodes and regressed branch
//! prediction on some CPUs). Dims / flags are packed into a meta `u32`
//! argument — same bit layout as the former packed opcodes.
//!
//! Numeric work is forwarded to [`coil_simd`] after packing nested
//! aggregates into contiguous `f64` / `i64` buffers.
//!
//! Int cells use exact arithmetic: a sum, product or quotient that would
//! overflow or divide by zero is an [`IntTrap`], which the runtime raises as a
//! panic, like the scalar ops. Dot products and matmul cells sum in index
//! order, as the scalar loop does.
//!
//! **Defensive posture:** malformed handles / shape mismatches do **not**
//! trap. Missing aggregates yield `0` (dot) or zero-filled cells
//! (matmul/zip/neg) so the runtime stays aligned with other silent-fallback
//! arms. Correctness for well-typed programs relies on the typechecker
//! and codegen never emitting these kernels with bad static shapes.

use common::Value;
use common::int_arith::{self, IntResult, IntTrap};

use crate::{Heap, ObjArray, ObjEnum, Object};

/// `out[i] = f(a[i], b[i])`, stopping at the first trap.
fn zip_i64(
    a: &[i64],
    b: &[i64],
    out: &mut [i64],
    f: fn(i64, i64) -> IntResult,
) -> Result<(), IntTrap> {
    for ((o, &x), &y) in out.iter_mut().zip(a).zip(b) {
        *o = f(x, y)?;
    }
    Ok(())
}

fn neg_i64(a: &[i64], out: &mut [i64]) -> Result<(), IntTrap> {
    for (o, &x) in out.iter_mut().zip(a) {
        *o = int_arith::neg(x)?;
    }
    Ok(())
}

fn scale_i64(a: &[i64], s: i64, out: &mut [i64]) -> Result<(), IntTrap> {
    for (o, &x) in out.iter_mut().zip(a) {
        *o = int_arith::mul(x, s)?;
    }
    Ok(())
}

fn dot_i64(a: &[i64], b: &[i64]) -> IntResult {
    a.iter().zip(b).try_fold(0i64, |acc, (&x, &y)| {
        int_arith::add(acc, int_arith::mul(x, y)?)
    })
}

/// Row-major `c = a (m×k) · b (k×n)`; each cell sums over `k` in order.
fn matmul_i64(
    a: &[i64],
    b: &[i64],
    c: &mut [i64],
    m: usize,
    k: usize,
    n: usize,
) -> Result<(), IntTrap> {
    for i in 0..m {
        for j in 0..n {
            let mut acc = 0i64;
            for t in 0..k {
                let (Some(&x), Some(&y)) = (a.get(i * k + t), b.get(t * n + j)) else {
                    continue;
                };
                acc = int_arith::add(acc, int_arith::mul(x, y)?)?;
            }
            if let Some(cell) = c.get_mut(i * n + j) {
                *cell = acc;
            }
        }
    }
    Ok(())
}

fn find_object(heap: &Heap, addr: u64) -> Option<Object> {
    heap.find_object_by_addr(addr)
}

/// Elements as words; a packed byte array is widened into a copy.
fn elements_of(obj: &Object) -> Option<std::borrow::Cow<'_, [Value]>> {
    match obj {
        Object::Array(gc) => Some(match gc.as_ref().words() {
            Some(w) => std::borrow::Cow::Borrowed(w),
            None => std::borrow::Cow::Owned(gc.as_ref().to_vec()),
        }),
        Object::Enum(gc) if gc.as_ref().is_tuple() => {
            Some(std::borrow::Cow::Borrowed(gc.as_ref().elements()))
        }
        _ => None,
    }
}

fn pack_f64_1d(heap: &Heap, v: Value, n: usize, out: &mut Vec<f64>) -> bool {
    let Some(obj) = find_object(heap, v.bits()) else {
        return false;
    };
    let Some(elems) = elements_of(&obj) else {
        return false;
    };
    let n = n.min(elems.len());
    out.clear();
    out.extend(elems[..n].iter().map(Value::as_float));
    true
}

fn pack_i64_1d(heap: &Heap, v: Value, n: usize, out: &mut Vec<i64>) -> bool {
    let Some(obj) = find_object(heap, v.bits()) else {
        return false;
    };
    let Some(elems) = elements_of(&obj) else {
        return false;
    };
    let n = n.min(elems.len());
    out.clear();
    out.extend(elems[..n].iter().map(Value::as_int));
    true
}

fn pack_f64_matrix(heap: &Heap, v: Value, m: usize, n: usize, out: &mut Vec<f64>) -> bool {
    let Some(outer) = find_object(heap, v.bits()) else {
        return false;
    };
    let Some(rows) = elements_of(&outer) else {
        return false;
    };
    if rows.len() < m {
        return false;
    }
    out.clear();
    out.reserve(m.saturating_mul(n));
    for row in rows.iter().take(m) {
        let Some(row_obj) = find_object(heap, row.bits()) else {
            return false;
        };
        let Some(cells) = elements_of(&row_obj) else {
            return false;
        };
        if cells.len() < n {
            return false;
        }
        out.extend(cells[..n].iter().map(Value::as_float));
    }
    true
}

fn pack_i64_matrix(heap: &Heap, v: Value, m: usize, n: usize, out: &mut Vec<i64>) -> bool {
    let Some(outer) = find_object(heap, v.bits()) else {
        return false;
    };
    let Some(rows) = elements_of(&outer) else {
        return false;
    };
    if rows.len() < m {
        return false;
    }
    out.clear();
    out.reserve(m.saturating_mul(n));
    for row in rows.iter().take(m) {
        let Some(row_obj) = find_object(heap, row.bits()) else {
            return false;
        };
        let Some(cells) = elements_of(&row_obj) else {
            return false;
        };
        if cells.len() < n {
            return false;
        }
        out.extend(cells[..n].iter().map(Value::as_int));
    }
    true
}

/// A tuple or an array of `values`, whose array words are `kind` (`common::WORD_*`).
fn alloc_aggregate(heap: &mut Heap, values: Vec<Value>, is_tuple: bool, kind: u8) -> Value {
    let addr = if is_tuple {
        let (object, _) = heap.alloc(
            ObjEnum::tuple(
                &values,
                common::pack_word_kinds(std::iter::repeat_n(kind, values.len())),
            ),
            Object::Enum,
        );
        object.addr()
    } else {
        let arr = ObjArray::from_values(values, heap).of_kind(kind);
        let (object, _) = heap.alloc(arr, Object::Array);
        object.addr()
    };
    Value::from(addr)
}

fn alloc_nested_matrix(
    heap: &mut Heap,
    cells: Vec<Value>,
    m: usize,
    n: usize,
    outer_is_tuple: bool,
    row_is_tuple: bool,
) -> Value {
    let mut rows = Vec::with_capacity(m);
    for i in 0..m {
        let start = i * n;
        let row = cells[start..start + n].to_vec();
        rows.push(alloc_aggregate(
            heap,
            row,
            row_is_tuple,
            common::WORD_SCALAR,
        ));
    }
    alloc_aggregate(heap, rows, outer_is_tuple, common::WORD_POINTER)
}

fn f64_to_values(cells: &[f64]) -> Vec<Value> {
    cells.iter().copied().map(Value::from).collect()
}

/// `byte` results keep their low 8 bits, as the scalar operators. A byte
/// operand is in `0..=255`, so the int op before this did not trap.
fn wrap_bytes(cells: &mut [i64], byte: bool) {
    if byte {
        cells.iter_mut().for_each(|v| *v &= 0xFF);
    }
}

fn i64_to_values(cells: &[i64]) -> Vec<Value> {
    cells.iter().copied().map(Value::from).collect()
}

/// `packed_dot(a, b, meta)` — `meta` bits match former `PackedDot` operands:
/// bits 0..15 length, bit 16 float elements, bit 17 `byte` elements (the
/// sum wraps modulo 256).
pub fn packed_dot(heap: &mut Heap, args: &[Value]) -> Result<Value, IntTrap> {
    if args.len() < 3 {
        return Ok(Value::default());
    }
    let a = args[0];
    let b = args[1];
    let ops = args[2].as_int() as u32;
    let len = (ops & 0xFFFF) as usize;
    let is_float = (ops & (1 << 16)) != 0;
    if is_float {
        let mut av = Vec::new();
        let mut bv = Vec::new();
        if !pack_f64_1d(heap, a, len, &mut av) {
            av.clear();
            av.resize(len, 0.0);
        }
        if !pack_f64_1d(heap, b, len, &mut bv) {
            bv.clear();
            bv.resize(len, 0.0);
        }
        let n = len.min(av.len()).min(bv.len());
        Ok(Value::from(coil_simd::dot_f64(&av[..n], &bv[..n])))
    } else {
        let mut av = Vec::new();
        let mut bv = Vec::new();
        if !pack_i64_1d(heap, a, len, &mut av) {
            av.clear();
            av.resize(len, 0);
        }
        if !pack_i64_1d(heap, b, len, &mut bv) {
            bv.clear();
            bv.resize(len, 0);
        }
        let n = len.min(av.len()).min(bv.len());
        let sum = dot_i64(&av[..n], &bv[..n])?;
        Ok(Value::from(if (ops & (1 << 17)) != 0 {
            sum & 0xFF
        } else {
            sum
        }))
    }
}

/// `packed_matmul(a, b, meta)` — former `PackedMatMul` operand layout:
/// bits 0..7 `m`, 8..15 `k`, 16..23 `n`, bit 24 float cells, bit 25 outer
/// tuple, bit 26 row tuple, bit 27 `byte` cells (each cell wraps modulo 256).
pub fn packed_matmul(heap: &mut Heap, args: &[Value]) -> Result<Value, IntTrap> {
    if args.len() < 3 {
        return Ok(Value::default());
    }
    let a = args[0];
    let b = args[1];
    let ops = args[2].as_int() as u32;
    let m = (ops & 0xFF) as usize;
    let k = ((ops >> 8) & 0xFF) as usize;
    let n = ((ops >> 16) & 0xFF) as usize;
    let is_float = (ops & (1 << 24)) != 0;
    let outer_is_tuple = (ops & (1 << 25)) != 0;
    let row_is_tuple = (ops & (1 << 26)) != 0;
    let c = if is_float {
        let mut a_cells = Vec::new();
        let mut b_cells = Vec::new();
        if !pack_f64_matrix(heap, a, m, k, &mut a_cells) {
            a_cells.clear();
            a_cells.resize(m.saturating_mul(k), 0.0);
        }
        if !pack_f64_matrix(heap, b, k, n, &mut b_cells) {
            b_cells.clear();
            b_cells.resize(k.saturating_mul(n), 0.0);
        }
        let mut c = vec![0.0; m.saturating_mul(n)];
        coil_simd::matmul_f64(&a_cells, &b_cells, &mut c, m, k, n);
        f64_to_values(&c)
    } else {
        let mut a_cells = Vec::new();
        let mut b_cells = Vec::new();
        if !pack_i64_matrix(heap, a, m, k, &mut a_cells) {
            a_cells.clear();
            a_cells.resize(m.saturating_mul(k), 0);
        }
        if !pack_i64_matrix(heap, b, k, n, &mut b_cells) {
            b_cells.clear();
            b_cells.resize(k.saturating_mul(n), 0);
        }
        let mut c = vec![0_i64; m.saturating_mul(n)];
        matmul_i64(&a_cells, &b_cells, &mut c, m, k, n)?;
        wrap_bytes(&mut c, (ops & (1 << 27)) != 0);
        i64_to_values(&c)
    };
    Ok(alloc_nested_matrix(
        heap,
        c,
        m,
        n,
        outer_is_tuple,
        row_is_tuple,
    ))
}

/// `packed_matrix_zip(a, b, meta)` — former `PackedMatrixZip` operand layout.
///
/// Meta:
/// - bits 0..7 `m`, 8..15 `n`, 16..23 `zip_kind`
/// - bit 24 input cells are `f64` (mask ops still return `0`/`1` integers)
/// - bit 25 outer tuple, bit 26 row tuple
/// - bit 27 scalar broadcast, bit 28 scalar is the left argument
/// - bit 29 `byte` cells (`+`, `-` and bitwise results wrap to `0..=255`)
///
/// `zip_kind`: 0 add, 1 sub, 2 eq, 3 ne, 4 lt, 5 le, 6 gt, 7 ge,
/// 8 and, 9 or, 10 xor, 11 shl, 12 shr, 13 intersect, 14 diff.
pub fn packed_matrix_zip(heap: &mut Heap, args: &[Value]) -> Result<Value, IntTrap> {
    if args.len() < 3 {
        return Ok(Value::default());
    }
    let a = args[0];
    let b = args[1];
    let ops = args[2].as_int() as u32;
    let m = (ops & 0xFF) as usize;
    let n = ((ops >> 8) & 0xFF) as usize;
    let zip_kind = ((ops >> 16) & 0xFF) as u8;
    let is_float = (ops & (1 << 24)) != 0;
    let outer_is_tuple = (ops & (1 << 25)) != 0;
    let row_is_tuple = (ops & (1 << 26)) != 0;
    let broadcast = (ops & (1 << 27)) != 0;
    let scalar_left = (ops & (1 << 28)) != 0;
    let byte_width = (ops & (1 << 29)) != 0;
    let len = m.saturating_mul(n);
    let mask = matches!(zip_kind, 2..=7 | 13 | 14);
    let c = if is_float && matches!(zip_kind, 0 | 1) {
        let (a_cells, b_cells) = pack_f64_pair(PackF64PairArgs {
            heap,
            a,
            b,
            m,
            n,
            len,
            broadcast,
            scalar_left,
        });
        let nlen = a_cells.len().min(b_cells.len());
        let mut out = vec![0.0; nlen];
        if zip_kind == 1 {
            coil_simd::zip_sub_f64(&a_cells[..nlen], &b_cells[..nlen], &mut out);
        } else {
            coil_simd::zip_add_f64(&a_cells[..nlen], &b_cells[..nlen], &mut out);
        }
        while out.len() < len {
            out.push(0.0);
        }
        f64_to_values(&out[..len])
    } else if is_float && mask {
        let (a_cells, b_cells) = pack_f64_pair(PackF64PairArgs {
            heap,
            a,
            b,
            m,
            n,
            len,
            broadcast,
            scalar_left,
        });
        let nlen = a_cells.len().min(b_cells.len());
        let mut out = vec![0_i64; len];
        coil_simd::zip_f64_mask(
            zip_kind,
            &a_cells[..nlen],
            &b_cells[..nlen],
            &mut out[..nlen],
        );
        i64_to_values(&out)
    } else {
        let (a_cells, b_cells) = pack_i64_pair(PackI64PairArgs {
            heap,
            a,
            b,
            m,
            n,
            len,
            broadcast,
            scalar_left,
        });
        let nlen = a_cells.len().min(b_cells.len());
        let mut out = vec![0_i64; len];
        if matches!(zip_kind, 0 | 1) {
            if zip_kind == 1 {
                zip_i64(
                    &a_cells[..nlen],
                    &b_cells[..nlen],
                    &mut out[..nlen],
                    int_arith::sub,
                )?;
            } else {
                zip_i64(
                    &a_cells[..nlen],
                    &b_cells[..nlen],
                    &mut out[..nlen],
                    int_arith::add,
                )?;
            }
            wrap_bytes(&mut out, byte_width);
        } else {
            // Element-wise `<<` / `>>` trap on a count outside 0..=63 like
            // the scalar ops (#1076); the kernels only see in-range counts.
            if matches!(zip_kind, 11 | 12) && b_cells[..nlen].iter().any(|c| !(0..64).contains(c)) {
                return Err(IntTrap::ShiftOutOfRange);
            }
            coil_simd::zip_i64_op(
                zip_kind,
                &a_cells[..nlen],
                &b_cells[..nlen],
                &mut out[..nlen],
                byte_width,
            );
        }
        i64_to_values(&out)
    };
    Ok(alloc_nested_matrix(
        heap,
        c,
        m,
        n,
        outer_is_tuple,
        row_is_tuple,
    ))
}

struct PackF64PairArgs<'a> {
    heap: &'a Heap,
    a: Value,
    b: Value,
    m: usize,
    n: usize,
    len: usize,
    broadcast: bool,
    scalar_left: bool,
}

fn pack_f64_pair(args: PackF64PairArgs<'_>) -> (Vec<f64>, Vec<f64>) {
    let PackF64PairArgs {
        heap,
        a,
        b,
        m,
        n,
        len,
        broadcast,
        scalar_left,
    } = args;
    if broadcast {
        let (matrix, scalar) = if scalar_left {
            (b, a.as_float())
        } else {
            (a, b.as_float())
        };
        let mut cells = Vec::new();
        if !pack_f64_matrix(heap, matrix, m, n, &mut cells) {
            cells.clear();
            cells.resize(len, 0.0);
        }
        let filled = vec![scalar; cells.len()];
        return if scalar_left {
            (filled, cells)
        } else {
            (cells, filled)
        };
    }
    let mut a_cells = Vec::new();
    let mut b_cells = Vec::new();
    if !pack_f64_matrix(heap, a, m, n, &mut a_cells) {
        a_cells.clear();
        a_cells.resize(len, 0.0);
    }
    if !pack_f64_matrix(heap, b, m, n, &mut b_cells) {
        b_cells.clear();
        b_cells.resize(len, 0.0);
    }
    (a_cells, b_cells)
}

struct PackI64PairArgs<'a> {
    heap: &'a Heap,
    a: Value,
    b: Value,
    m: usize,
    n: usize,
    len: usize,
    broadcast: bool,
    scalar_left: bool,
}

fn pack_i64_pair(args: PackI64PairArgs<'_>) -> (Vec<i64>, Vec<i64>) {
    let PackI64PairArgs {
        heap,
        a,
        b,
        m,
        n,
        len,
        broadcast,
        scalar_left,
    } = args;
    if broadcast {
        let (matrix, scalar) = if scalar_left {
            (b, a.as_int())
        } else {
            (a, b.as_int())
        };
        let mut cells = Vec::new();
        if !pack_i64_matrix(heap, matrix, m, n, &mut cells) {
            cells.clear();
            cells.resize(len, 0);
        }
        let filled = vec![scalar; cells.len()];
        return if scalar_left {
            (filled, cells)
        } else {
            (cells, filled)
        };
    }
    let mut a_cells = Vec::new();
    let mut b_cells = Vec::new();
    if !pack_i64_matrix(heap, a, m, n, &mut a_cells) {
        a_cells.clear();
        a_cells.resize(len, 0);
    }
    if !pack_i64_matrix(heap, b, m, n, &mut b_cells) {
        b_cells.clear();
        b_cells.resize(len, 0);
    }
    (a_cells, b_cells)
}

/// `packed_matrix_neg(a, meta)` — former `PackedMatrixNeg` operand layout.
pub fn packed_matrix_neg(heap: &mut Heap, args: &[Value]) -> Result<Value, IntTrap> {
    if args.len() < 2 {
        return Ok(Value::default());
    }
    let a = args[0];
    let ops = args[1].as_int() as u32;
    let m = (ops & 0xFF) as usize;
    let n = ((ops >> 8) & 0xFF) as usize;
    let is_float = (ops & (1 << 16)) != 0;
    let outer_is_tuple = (ops & (1 << 17)) != 0;
    let row_is_tuple = (ops & (1 << 18)) != 0;
    let bit_not = (ops & (1 << 19)) != 0;
    let byte_width = (ops & (1 << 20)) != 0;
    let len = m.saturating_mul(n);
    let c = if is_float {
        let mut a_cells = Vec::new();
        if !pack_f64_matrix(heap, a, m, n, &mut a_cells) {
            a_cells.clear();
            a_cells.resize(len, 0.0);
        }
        let mut out = vec![0.0; a_cells.len()];
        coil_simd::zip_neg_f64(&a_cells, &mut out);
        f64_to_values(&out)
    } else {
        let mut a_cells = Vec::new();
        if !pack_i64_matrix(heap, a, m, n, &mut a_cells) {
            a_cells.clear();
            a_cells.resize(len, 0);
        }
        let mut out = vec![0_i64; a_cells.len()];
        if bit_not {
            coil_simd::zip_i64_not(&a_cells, &mut out, byte_width);
        } else {
            neg_i64(&a_cells, &mut out)?;
            wrap_bytes(&mut out, byte_width);
        }
        i64_to_values(&out)
    };
    Ok(alloc_nested_matrix(
        heap,
        c,
        m,
        n,
        outer_is_tuple,
        row_is_tuple,
    ))
}

/// Zip / broadcast / negate for 1-D aggregates (`[T; N]` / `(T,…)`).
///
/// Meta bitfield:
/// - bits 0..15: length
/// - bits 16..23: op — 0=add, 1=sub, 2=mul, 3=div, 4=neg
/// - bit 24: float elements
/// - bit 25: result is tuple (else array)
/// - bit 26: broadcast mode (`args[1]` is scalar; ignored for neg)
/// - bit 27: scalar is on the left (broadcast only; matters for sub/div)
/// - bit 28: `byte` elements (each result wraps modulo 256)
pub fn packed_vec_arith(heap: &mut Heap, args: &[Value]) -> Result<Value, IntTrap> {
    if args.len() < 2 {
        return Ok(Value::default());
    }
    let ops = args[args.len() - 1].as_int() as u32;
    let len = (ops & 0xFFFF) as usize;
    let op = ((ops >> 16) & 0xFF) as u8;
    let is_float = (ops & (1 << 24)) != 0;
    let is_tuple = (ops & (1 << 25)) != 0;
    let broadcast = (ops & (1 << 26)) != 0;
    let scalar_left = (ops & (1 << 27)) != 0;
    let wrap = |o: &mut [i64]| wrap_bytes(o, (ops & (1 << 28)) != 0);

    if op == 4 {
        // Unary neg: args = [vec, meta]
        let out = if is_float {
            let mut a = Vec::new();
            if !pack_f64_1d(heap, args[0], len, &mut a) {
                a.clear();
                a.resize(len, 0.0);
            }
            let n = len.min(a.len());
            let mut o = vec![0.0; n];
            coil_simd::zip_neg_f64(&a[..n], &mut o);
            while o.len() < len {
                o.push(0.0);
            }
            f64_to_values(&o[..len])
        } else {
            let mut a = Vec::new();
            if !pack_i64_1d(heap, args[0], len, &mut a) {
                a.clear();
                a.resize(len, 0);
            }
            let n = len.min(a.len());
            let mut o = vec![0_i64; n];
            neg_i64(&a[..n], &mut o)?;
            while o.len() < len {
                o.push(0);
            }
            wrap(&mut o);
            i64_to_values(&o[..len])
        };
        return Ok(alloc_aggregate(heap, out, is_tuple, common::WORD_SCALAR));
    }

    if args.len() < 3 {
        return Ok(Value::default());
    }
    let lhs = args[0];
    let rhs = args[1];

    if broadcast {
        let (vec_v, sc_v) = if scalar_left { (rhs, lhs) } else { (lhs, rhs) };
        let out = if is_float {
            let mut a = Vec::new();
            if !pack_f64_1d(heap, vec_v, len, &mut a) {
                a.clear();
                a.resize(len, 0.0);
            }
            let n = len.min(a.len());
            let a = &a[..n];
            let s = sc_v.as_float();
            let mut o = vec![0.0; a.len()];
            match op {
                2 if !scalar_left => coil_simd::scale_f64(a, s, &mut o),
                2 => coil_simd::scale_f64(a, s, &mut o), // mul commutative
                _ => {
                    let b = vec![s; a.len()];
                    match op {
                        0 if !scalar_left => coil_simd::zip_add_f64(a, &b, &mut o),
                        0 => coil_simd::zip_add_f64(&b, a, &mut o),
                        1 if !scalar_left => coil_simd::zip_sub_f64(a, &b, &mut o),
                        1 => coil_simd::zip_sub_f64(&b, a, &mut o),
                        3 if !scalar_left => coil_simd::zip_div_f64(a, &b, &mut o),
                        3 => coil_simd::zip_div_f64(&b, a, &mut o),
                        _ => coil_simd::zip_add_f64(a, &b, &mut o),
                    }
                }
            }
            while o.len() < len {
                o.push(0.0);
            }
            f64_to_values(&o[..len])
        } else {
            let mut a = Vec::new();
            if !pack_i64_1d(heap, vec_v, len, &mut a) {
                a.clear();
                a.resize(len, 0);
            }
            let n = len.min(a.len());
            let a = &a[..n];
            let s = sc_v.as_int();
            let mut o = vec![0_i64; a.len()];
            match op {
                2 => scale_i64(a, s, &mut o)?,
                _ => {
                    let b = vec![s; a.len()];
                    match op {
                        0 => zip_i64(a, &b, &mut o, int_arith::add)?,
                        1 if !scalar_left => zip_i64(a, &b, &mut o, int_arith::sub)?,
                        1 => zip_i64(&b, a, &mut o, int_arith::sub)?,
                        3 if !scalar_left => zip_i64(a, &b, &mut o, int_arith::div)?,
                        3 => zip_i64(&b, a, &mut o, int_arith::div)?,
                        _ => zip_i64(a, &b, &mut o, int_arith::add)?,
                    }
                }
            }
            while o.len() < len {
                o.push(0);
            }
            wrap(&mut o);
            i64_to_values(&o[..len])
        };
        return Ok(alloc_aggregate(heap, out, is_tuple, common::WORD_SCALAR));
    }

    let out = if is_float {
        let mut av = Vec::new();
        let mut bv = Vec::new();
        if !pack_f64_1d(heap, lhs, len, &mut av) {
            av.clear();
            av.resize(len, 0.0);
        }
        if !pack_f64_1d(heap, rhs, len, &mut bv) {
            bv.clear();
            bv.resize(len, 0.0);
        }
        let n = len.min(av.len()).min(bv.len());
        let mut o = vec![0.0; n];
        match op {
            1 => coil_simd::zip_sub_f64(&av[..n], &bv[..n], &mut o),
            2 => coil_simd::zip_mul_f64(&av[..n], &bv[..n], &mut o),
            3 => coil_simd::zip_div_f64(&av[..n], &bv[..n], &mut o),
            _ => coil_simd::zip_add_f64(&av[..n], &bv[..n], &mut o),
        }
        while o.len() < len {
            o.push(0.0);
        }
        f64_to_values(&o[..len])
    } else {
        let mut av = Vec::new();
        let mut bv = Vec::new();
        if !pack_i64_1d(heap, lhs, len, &mut av) {
            av.clear();
            av.resize(len, 0);
        }
        if !pack_i64_1d(heap, rhs, len, &mut bv) {
            bv.clear();
            bv.resize(len, 0);
        }
        let n = len.min(av.len()).min(bv.len());
        let mut o = vec![0_i64; n];
        match op {
            1 => zip_i64(&av[..n], &bv[..n], &mut o, int_arith::sub)?,
            2 => zip_i64(&av[..n], &bv[..n], &mut o, int_arith::mul)?,
            3 => zip_i64(&av[..n], &bv[..n], &mut o, int_arith::div)?,
            _ => zip_i64(&av[..n], &bv[..n], &mut o, int_arith::add)?,
        }
        while o.len() < len {
            o.push(0);
        }
        wrap(&mut o);
        i64_to_values(&o[..len])
    };
    Ok(alloc_aggregate(heap, out, is_tuple, common::WORD_SCALAR))
}

/// Stable host-native names (also used by codegen `native_id` lookup).
pub const PACKED_DOT: &str = "packed_dot";
pub const PACKED_MATMUL: &str = "packed_matmul";
pub const PACKED_MATRIX_ZIP: &str = "packed_matrix_zip";
pub const PACKED_MATRIX_NEG: &str = "packed_matrix_neg";
pub const PACKED_VEC_ARITH: &str = "packed_vec_arith";

#[cfg(test)]
mod tests {
    use super::*;
    use common::Value;

    fn alloc_array(heap: &mut Heap, elems: Vec<i64>) -> Value {
        let values: Vec<Value> = elems.into_iter().map(Value::from).collect();
        alloc_aggregate(heap, values, false, common::WORD_SCALAR)
    }

    fn alloc_matrix2(heap: &mut Heap, rows: [[i64; 2]; 2]) -> Value {
        let r0 = alloc_array(heap, vec![rows[0][0], rows[0][1]]);
        let r1 = alloc_array(heap, vec![rows[1][0], rows[1][1]]);
        alloc_aggregate(heap, vec![r0, r1], false, common::WORD_POINTER)
    }

    fn alloc_array_f(heap: &mut Heap, elems: Vec<f64>) -> Value {
        let values: Vec<Value> = elems.into_iter().map(Value::from).collect();
        alloc_aggregate(heap, values, false, common::WORD_SCALAR)
    }

    fn alloc_matrix2_f(heap: &mut Heap, rows: [[f64; 2]; 2]) -> Value {
        let r0 = alloc_array_f(heap, vec![rows[0][0], rows[0][1]]);
        let r1 = alloc_array_f(heap, vec![rows[1][0], rows[1][1]]);
        alloc_aggregate(heap, vec![r0, r1], false, common::WORD_POINTER)
    }

    fn aggregate_elements(heap: &Heap, v: Value) -> Option<Vec<Value>> {
        let obj = find_object(heap, v.bits())?;
        elements_of(&obj).map(|e| e.to_vec())
    }

    #[test]
    fn packed_dot_int_sums_products() {
        let mut heap = Heap::default();
        let a = alloc_array(&mut heap, vec![1, 2, 3]);
        let b = alloc_array(&mut heap, vec![4, 5, 6]);
        let meta = Value::from(3_i64); // length=3, int
        let out = packed_dot(&mut heap, &[a, b, meta]).unwrap();
        assert_eq!(out.as_int(), 32); // 1*4+2*5+3*6
    }

    #[test]
    fn packed_dot_float_long() {
        let mut heap = Heap::default();
        let a_vals: Vec<f64> = (0..64).map(|i| i as f64).collect();
        let b_vals: Vec<f64> = (0..64).map(|i| (i as f64) * 0.5).collect();
        let expect: f64 = a_vals.iter().zip(&b_vals).map(|(x, y)| x * y).sum();
        let a = alloc_array_f(&mut heap, a_vals);
        let b = alloc_array_f(&mut heap, b_vals);
        let meta = Value::from((64_i64) | (1 << 16));
        let out = packed_dot(&mut heap, &[a, b, meta]).unwrap();
        assert!((out.as_float() - expect).abs() < 1e-6);
    }

    #[test]
    fn packed_matmul_2x2_int() {
        let mut heap = Heap::default();
        let a = alloc_matrix2(&mut heap, [[1, 2], [3, 4]]);
        let b = alloc_matrix2(&mut heap, [[5, 6], [7, 8]]);
        // m=2,k=2,n=2
        let meta = Value::from((2 | (2 << 8) | (2 << 16)) as i64);
        let out = packed_matmul(&mut heap, &[a, b, meta]).unwrap();
        let rows = aggregate_elements(&heap, out).expect("rows");
        assert_eq!(rows.len(), 2);
        let r0 = aggregate_elements(&heap, rows[0]).expect("r0");
        let r1 = aggregate_elements(&heap, rows[1]).expect("r1");
        assert_eq!(r0[0].as_int(), 19);
        assert_eq!(r0[1].as_int(), 22);
        assert_eq!(r1[0].as_int(), 43);
        assert_eq!(r1[1].as_int(), 50);
    }

    #[test]
    fn packed_matmul_2x2_float() {
        let mut heap = Heap::default();
        let a = alloc_matrix2_f(&mut heap, [[1.0, 2.0], [3.0, 4.0]]);
        let b = alloc_matrix2_f(&mut heap, [[5.0, 6.0], [7.0, 8.0]]);
        let meta = Value::from((2 | (2 << 8) | (2 << 16) | (1 << 24)) as i64);
        let out = packed_matmul(&mut heap, &[a, b, meta]).unwrap();
        let rows = aggregate_elements(&heap, out).expect("rows");
        let r0 = aggregate_elements(&heap, rows[0]).expect("r0");
        assert!((r0[0].as_float() - 19.0).abs() < 1e-9);
        assert!((r0[1].as_float() - 22.0).abs() < 1e-9);
    }

    #[test]
    fn packed_matrix_zip_add_and_neg() {
        let mut heap = Heap::default();
        let a = alloc_matrix2(&mut heap, [[1, 2], [3, 4]]);
        let b = alloc_matrix2(&mut heap, [[1, 1], [1, 1]]);
        let add_meta = Value::from((2 | (2 << 8)) as i64); // Add
        let sum = packed_matrix_zip(&mut heap, &[a, b, add_meta]).unwrap();
        let rows = aggregate_elements(&heap, sum).expect("rows");
        let r0 = aggregate_elements(&heap, rows[0]).expect("r0");
        assert_eq!(r0[0].as_int(), 2);

        let neg_meta = Value::from((2 | (2 << 8)) as i64);
        let neg = packed_matrix_neg(&mut heap, &[a, neg_meta]).unwrap();
        let nrows = aggregate_elements(&heap, neg).expect("nrows");
        let n0 = aggregate_elements(&heap, nrows[0]).expect("n0");
        assert_eq!(n0[0].as_int(), -1);
    }

    #[test]
    fn packed_vec_arith_zip_mul_and_broadcast() {
        let mut heap = Heap::default();
        let a = alloc_array(&mut heap, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        let b = alloc_array(&mut heap, vec![2, 2, 2, 2, 2, 2, 2, 2]);
        // len=8, op=mul(2), int, array
        let mul_meta = Value::from((8 | (2 << 16)) as i64);
        let prod = packed_vec_arith(&mut heap, &[a, b, mul_meta]).unwrap();
        let elems = aggregate_elements(&heap, prod).expect("prod");
        assert_eq!(elems[0].as_int(), 2);
        assert_eq!(elems[7].as_int(), 16);

        // broadcast mul: vec * 3
        let scale_meta = Value::from((8 | (2 << 16) | (1 << 26)) as i64);
        let scaled = packed_vec_arith(&mut heap, &[a, Value::from(3_i64), scale_meta]).unwrap();
        let se = aggregate_elements(&heap, scaled).expect("scaled");
        assert_eq!(se[0].as_int(), 3);
        assert_eq!(se[7].as_int(), 24);
    }

    #[test]
    fn packed_vec_arith_neg_and_float_div() {
        let mut heap = Heap::default();
        let a = alloc_array(&mut heap, vec![1, -2, 3, -4, 5, -6, 7, -8]);
        // unary neg: args = [vec, meta]; op=4
        let neg_meta = Value::from((8 | (4 << 16) | (1 << 25)) as i64); // tuple result
        let neg = packed_vec_arith(&mut heap, &[a, neg_meta]).unwrap();
        let ne = aggregate_elements(&heap, neg).expect("neg");
        assert_eq!(ne.len(), 8);
        assert_eq!(ne[0].as_int(), -1);
        assert_eq!(ne[7].as_int(), 8);

        let fa = alloc_array_f(&mut heap, vec![2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0, 16.0]);
        let fb = alloc_array_f(&mut heap, vec![2.0; 8]);
        let div_meta = Value::from((8 | (3 << 16) | (1 << 24)) as i64); // div + float
        let quot = packed_vec_arith(&mut heap, &[fa, fb, div_meta]).unwrap();
        let qe = aggregate_elements(&heap, quot).expect("quot");
        assert!((qe[0].as_float() - 1.0).abs() < 1e-12);
        assert!((qe[7].as_float() - 8.0).abs() < 1e-12);
    }

    #[test]
    fn packed_vec_arith_broadcast_scalar_left_sub() {
        let mut heap = Heap::default();
        let v = alloc_array(&mut heap, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        // 10 - v  (broadcast + scalar_left + sub)
        let meta = Value::from((8 | (1 << 16) | (1 << 26) | (1 << 27)) as i64);
        let out = packed_vec_arith(&mut heap, &[Value::from(10_i64), v, meta]).unwrap();
        let elems = aggregate_elements(&heap, out).expect("sub");
        assert_eq!(elems[0].as_int(), 9);
        assert_eq!(elems[7].as_int(), 2);
    }

    #[test]
    fn packed_vec_arith_short_args_and_bad_handle_are_silent() {
        let mut heap = Heap::default();
        assert_eq!(packed_vec_arith(&mut heap, &[]).unwrap().as_int(), 0);
        // Unary path with too-few args still needs meta; binary needs 3.
        assert_eq!(
            packed_vec_arith(&mut heap, &[Value::from(1_i64)])
                .unwrap()
                .as_int(),
            0
        );
        let meta = Value::from((8 | (2 << 16)) as i64); // zip mul
        let missing =
            packed_vec_arith(&mut heap, &[Value::from(0_i64), Value::from(0_i64), meta]).unwrap();
        let elems = aggregate_elements(&heap, missing).expect("zero-filled");
        assert_eq!(elems.len(), 8);
        assert!(elems.iter().all(|v| v.as_int() == 0));
    }

    #[test]
    fn packed_matrix_zip_sub_float() {
        let mut heap = Heap::default();
        let a = alloc_matrix2_f(&mut heap, [[5.0, 7.0], [9.0, 11.0]]);
        let b = alloc_matrix2_f(&mut heap, [[1.0, 2.0], [3.0, 4.0]]);
        let meta = Value::from((2 | (2 << 8) | (1 << 16) | (1 << 24)) as i64); // sub + float
        let diff = packed_matrix_zip(&mut heap, &[a, b, meta]).unwrap();
        let rows = aggregate_elements(&heap, diff).expect("rows");
        let r0 = aggregate_elements(&heap, rows[0]).expect("r0");
        assert!((r0[0].as_float() - 4.0).abs() < 1e-12);
        assert!((r0[1].as_float() - 5.0).abs() < 1e-12);
    }

    #[test]
    fn packed_int_ops_trap() {
        let mut heap = Heap::default();
        let big = alloc_array(&mut heap, vec![i64::MAX, 1]);
        let one = alloc_array(&mut heap, vec![1, 1]);
        let zero = alloc_array(&mut heap, vec![0, 0]);
        let len2 = 2u32;
        assert_eq!(
            packed_dot(&mut heap, &[big, one, Value::from(i64::from(len2))]),
            Err(IntTrap::Overflow)
        );
        assert_eq!(
            packed_vec_arith(&mut heap, &[big, one, Value::from(i64::from(len2))]),
            Err(IntTrap::Overflow)
        );
        let div = len2 | (3 << 16);
        assert_eq!(
            packed_vec_arith(&mut heap, &[one, zero, Value::from(i64::from(div))]),
            Err(IntTrap::DivByZero)
        );
    }
}

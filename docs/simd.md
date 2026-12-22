---
title: Using SIMD in Coil
description: Process blocks of numbers or bytes with the portable simd module and target-specific operations.
---

# Using SIMD in Coil

SIMD applies one operation to several values, called lanes. Coil's built-in
`simd` module gives you a choice of whole-vector helpers, manual blocks and
target-specific names. Use plain Coil for a baseline and measure before
changing a hot loop. The native compiler can check the range and storage
once for a simple loop over full blocks. For example, start at zero,
test `i + 1 < a.len()`, use `load2` and `store2` at index `i`, then advance
by two. Handle an odd final element after the loop. For bytes, test
`i + 15 < a.len()` and advance by 16. Calls that can resize a vector or
unrecognized loop shapes can leave checks inside the loop.

## Add two vectors

`add`, `sub`, `mul` and `div` accept two equal-length `Vec<float>` values
and return a new vector. They handle an odd last element. Mismatched
lengths panic.

```coil
use simd::add;

fn main() {
    let a = Vec::from([1.0, 2.0, 3.0]);
    let b = Vec::from([4.0, 5.0, 6.0]);
    let result = add(a, b);
    if result[2] != 9.0 {
        panic "unexpected sum";
    }
}
```

Save the snippet as `sum.coil` and run `coil sum.coil`. The module ships
with the compiler. These examples need no external dependencies.

## Work in blocks

This example marks bytes with their high bit set. It processes 16 bytes at
a time and handles the remaining bytes individually. The same source runs
on x86-64 and AArch64.

```coil
use simd::{load_bytes, store_bytes, lt_i8x16, splat8};

fn mark_high(Vec<byte> data) {
    let zero = splat8(0);
    let i = 0;
    while i + 15 < data.len() {
        let block = load_bytes(data, i);
        let mask = lt_i8x16(block, zero);
        store_bytes(data, i, mask);
        i += 16;
    }
    while i < data.len() {
        if (data[i] as int) >= 128 {
            data[i] = 255 as byte;
        } else {
            data[i] = 0 as byte;
        }
        i += 1;
    }
}

fn main() {
    let data: Vec<byte> = Vec::new();
    let i = 0;
    while i < 17 {
        data.push((120 + i) as byte);
        i += 1;
    }
    mark_high(data);
    if (data[7] as int) != 0 || (data[8] as int) != 255 || (data[16] as int) != 255 {
        panic "unexpected mask";
    }
}
```

A byte with its high bit set is negative as a signed eight-bit integer.
`lt_i8x16` produces all ones for each true lane and zero otherwise.
Use `ult_i8x16` for unsigned order. For other widths, substitute the
corresponding layout suffix.

## Choose a layout

| Layout | Make a block | Read the lanes | Example operation |
| --- | --- | --- | --- |
| `I8x16` | `pack8(tuple)` or `splat8(x)` | `unpack8(v)` | `add_i8x16` |
| `I16x8` | `pack16(tuple)` or `splat16(x)` | `unpack16(v)` | `mul_i16x8` |
| `I32x4` | `pack32(tuple)` or `splat32(x)` | `unpack32(v)` | `sub_i32x4` |
| `I64x2` | `(x, y)` | `let (x, y) = v;` | `iadd2` |
| `F64x2` | `(x, y)` | `let (x, y) = v;` | `mul2` |

The four 128-bit integer layouts are aliases of the same two-word tuple.
The operation determines how to interpret the bits. Lane zero starts in
the low bits of the first word. Packing keeps the low bits and unpacking
sign extends, so `unpack16(splat16(65535))` gives eight copies of -1.
Keep values packed between operations to avoid temporary tuples.

- Integer arithmetic wraps independently in each lane. Ordinary checked
  Coil arithmetic keeps its overflow behavior.
- `eq_i16x8`, `lt_i16x8` and `ult_i16x8` produce masks. Use
  `select_bits(mask, yes, no)` to choose values, or `any_bits` and
  `all_bits` to test the mask.
- `reverse_i16x8` reverses all lanes. `zip_low_i16x8(a, b)` interleaves
  the first halves as `a0, b0, a1, b1, …`. `zip_high_i16x8` uses the
  second halves.
- `sum_i16x8` adds signed lanes into an `int`. All integer layouts
  support these comparisons, shuffles and sums. A 64-bit sum wraps.

For preallocated storage use `load2` and `store2` on two floats,
`iload2` and `istore2` on two integers, or `load_bytes` and
`store_bytes` on 16 bytes. Indices count elements from zero. Unaligned
starts work. An incomplete block panics, so guard the entire range before
calling. Stores follow normal Coil copy-on-write rules.

## Use target-specific operations

Prefer the portable spelling when code should work across targets. If
porting an existing algorithm, select imports at compile time so only
the matching architecture's names are resolved.

```coil
use target;

comptime if target::arch() == "x86_64" {
    use simd::mm_add_pd as plus;
} else if target::arch() == "aarch64" {
    use simd::vaddq_f64 as plus;
} else {
    use simd::add2 as plus;
}

fn main() {
    let (a, b) = plus((1.0, 2.0), (3.0, 4.0));
    if a != 4.0 || b != 6.0 {
        panic "unexpected lanes";
    }
}
```

`F64x4`, `F64x8`, `I64x4` and `I64x8` are flat tuples with four or
eight lanes. Use operations such as `add4` and `imul8`. Cranelift splits
these logical widths into 128-bit groups, including for x86 names like
`mm256_add_pd`. A wider name does not guarantee a single YMM or ZMM instruction.

For a local benchmark use `coil package --target-cpu native sum.coil -o sum`.
A package built this way can require features specific to the build CPU.
Choose a compatible target CPU when distributing it to other machines.

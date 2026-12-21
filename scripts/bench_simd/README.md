# Can userland SIMD replace coil-simd?

**Keep the Rust bulk kernels for now.** Explicit Coil SIMD helped byte XOR
and beat the fixed eight-lane Rust add wrapper when written as four local
pairs. The Rust slice kernels still won every bulk workload. Even the best
bulk result for explicit Coil SIMD took about 25 times as long as Rust.

## Reproduce

From the repository root, with the matching coil-stdlib checkout next door,
a release compiler and its host link kit:

```sh
cargo build --release --bin coil
cargo build --release -p coil-rt
python3 scripts/bench_simd/run.py --json /tmp/simd-samples.json
```

The runner compiles [Coil](kernels.coil) with native CPU features and call
folding off. It builds the existing dependency-free `coil-simd` crate with
`rustc -O` and links a separate [timing driver](kernels.rs). No new Rust
implementation runs inside Coil. Rerun on each CPU of interest. To pin
the run on Linux, prefix the Python command with `taskset -c 2` or choose
an available CPU.

## Bulk results

Median nanoseconds per element, lower is better. The last column divides
the unrounded explicit SIMD time by Rust time. Each map reuses its output.

| Elements | Work | Scalar Coil | Explicit Coil SIMD | Rust | SIMD / Rust |
| ---: | --- | ---: | ---: | ---: | ---: |
| 256 | f64 add | 2.415 | 9.374 | 0.128 | 73.4× |
| 256 | i64 wrapping multiply | 4.020 | 10.732 | 0.163 | 65.7× |
| 256 | byte XOR | 3.589 | 1.712 | 0.026 | 65.0× |
| 256 | f64 dot | 1.803 | 4.796 | 0.118 | 40.5× |
| 8,192 | f64 add | 2.403 | 9.398 | 0.237 | 39.6× |
| 8,192 | i64 wrapping multiply | 3.787 | 10.864 | 0.228 | 47.7× |
| 8,192 | byte XOR | 3.504 | 1.588 | 0.015 | 108.4× |
| 8,192 | f64 dot | 1.761 | 4.669 | 0.152 | 30.7× |
| 262,147 | f64 add | 2.406 | 9.582 | 0.300 | 31.9× |
| 262,147 | i64 wrapping multiply | 3.828 | 11.064 | 0.300 | 36.8× |
| 262,147 | byte XOR | 3.535 | 1.718 | 0.032 | 54.3× |
| 262,147 | f64 dot | 1.697 | 4.729 | 0.186 | 25.5× |

The allocating `simd::add` convenience function took 4.888, 6.217 and
5.841 ns/element at the three sizes. It indexes inputs and pushes output
directly. Despite allocating, it beat repeated calls to `load2` and
`store2`. Scalar Coil was faster still. The explicit byte loop processed
16 elements per block and beat scalar Coil by 2.1–2.2×.

## Fixed eight-lane addition

This separate test repeatedly adds eight constants to eight accumulators,
then checks the sum. There is no vector indexing in the Coil loop.

| Implementation | ns per lane per update |
| --- | ---: |
| Eight scalar Coil locals | 0.142 |
| Four Coil `add2` calls | 0.287 |
| One Coil `add8` call | 0.648 |
| Rust `lanes::add_f64` | 0.930 |

Rust alternates two arrays through the existing eight-lane API, including
its dispatch cost. Coil can keep local pairs in registers. This comparison
measures those API costs and cannot predict slice throughput. The Rust
chain's three process medians ranged from 0.538 to 1.085 ns. Only the
four-pair formulation consistently beat the Rust wrapper, and the scalar
locals beat both.

## Interpretation and next steps

The generated x86-64 loop contains `vaddpd`, but each accumulator is
reassembled with moves and split with a shuffle on each trip. In the
preallocated add map, each pair still calls two load helpers and a store
helper. A packed instruction inside each helper does little to amortize
calls, array checks and moving values across the scalar ABI. Register width
alone cannot explain the measured differences.

1. Keep pairs as Cranelift vector values across loop back edges and chained
   operations. Check the eight-lane loop for fewer inserts and extracts.
2. Hoist array representation and range checks across consecutive blocks,
   preserving copy-on-write, bounds failures and tail behavior. Check for
   helper calls inside the hot loop and repeat all three sizes.
3. Before retiring a Rust kernel, compare end-to-end applications including
   runtime dispatch and conversion costs on both x86-64 and AArch64. Check
   float rounding and special values separately. These benchmarks do not
   cover matrix multiplication, byte scans or every runtime path.

## Measurement details

- Linux x86-64, AMD EPYC 9V74, one logical CPU pinned with `taskset -c 2`,
  rustc 1.100.1, Coil revision `341f8c8f`, release build with LTO disabled
  and 16 codegen units. Rust selected AVX-512. Cranelift used 128-bit
  groups. Results describe this shared host only.
- Each executable ran three times, changing which ran first. Each size
  had one warm-up and nine measured rounds per process. Reported values
  are medians of 27 per-element times from monotonic clocks. The optional
  JSON includes all samples in process order. Rust byte XOR at 8,192
  elements was noisy, with process medians of 0.014, 0.014 and 0.072 ns.
- Coil processes about 1,048,576 elements per bulk sample. Rust repeats
  the same buffers 64 times as often to time its short kernels. The chain
  uses 262,144 updates per Coil sample and four times that for Rust.
  Buffer setup, process startup, printing and correctness checks are
  excluded. Reusing the buffers measures warm throughput.
- The scalar loops use `!=` as a termination test. MIR inspection confirmed
  scalar indexing and arithmetic in all four, avoiding automatic vector
  lowering. These results do not rank idiomatic auto-vectorized Coil.
- Both drivers consume a result every pass and validate the maps and dot
  product outside timing. The largest size exercises a scalar tail. Inputs
  are small integer values so the dot products are exact across reduction
  orders and fused operations. Rust runs directly on typed slices, excluding
  any Coil-to-runtime transition.

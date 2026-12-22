# Can userland SIMD replace coil-simd?

**Keep the Rust bulk kernels for now.** Explicit blocks beat scalar
Coil on all four bulk workloads here. The Rust slice kernels still
win. For a loop over local values, four calls to `add2` can keep the
accumulators packed across iterations and beat the Rust wrapper.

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

Median nanoseconds per element, lower is better. Each map reuses its
output. “Before” is the same explicit SIMD code with the original
compiler at `341f8c8f`. Other columns come from the new run. Ratios
use unrounded medians. Scalar / SIMD measures the speedup over scalar
Coil. SIMD / Rust measures the remaining gap to Rust.

| Elements | Work | Scalar Coil | SIMD before | SIMD now | Rust | Scalar / SIMD | SIMD / Rust |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 256 | f64 add | 2.332 | 9.374 | 0.643 | 0.121 | 3.6× | 5.3× |
| 256 | i64 wrapping multiply | 3.880 | 10.732 | 0.666 | 0.120 | 5.8× | 5.5× |
| 256 | byte XOR | 3.461 | 1.712 | 0.186 | 0.026 | 18.7× | 7.1× |
| 256 | f64 dot | 1.762 | 4.796 | 0.609 | 0.118 | 2.9× | 5.1× |
| 8,192 | f64 add | 2.442 | 9.398 | 0.634 | 0.220 | 3.8× | 2.9× |
| 8,192 | i64 wrapping multiply | 3.810 | 10.864 | 0.633 | 0.245 | 6.0× | 2.6× |
| 8,192 | byte XOR | 3.529 | 1.588 | 0.102 | 0.013 | 34.5× | 7.6× |
| 8,192 | f64 dot | 1.769 | 4.669 | 0.554 | 0.148 | 3.2× | 3.7× |
| 262,147 | f64 add | 2.470 | 9.582 | 0.665 | 0.293 | 3.7× | 2.3× |
| 262,147 | i64 wrapping multiply | 3.813 | 11.064 | 0.715 | 0.295 | 5.3× | 2.4× |
| 262,147 | byte XOR | 3.484 | 1.718 | 0.107 | 0.032 | 32.6× | 3.4× |
| 262,147 | f64 dot | 1.733 | 4.729 | 0.597 | 0.183 | 2.9× | 3.3× |

The allocating `simd::add` convenience function took 4.744, 6.146 and
5.895 ns/element at the three sizes. It indexes inputs and pushes output
directly. Reuse an output buffer when measuring arithmetic throughput.

## Fixed eight-lane addition

This separate test repeatedly adds eight constants to eight accumulators,
then checks the sum. There is no vector indexing in the Coil loop.

| Implementation | ns per lane per update |
| --- | ---: |
| Eight scalar Coil locals | 0.135 |
| Four Coil `add2` calls | 0.121 |
| One Coil `add8` call | 0.609 |
| Rust `lanes::add_f64` | 0.536 |

Rust alternates two arrays through the existing eight-lane API, including
its dispatch cost. Coil can keep local pairs in registers. This comparison
measures those API costs and cannot predict slice throughput.

## Why the results changed

Originally each two-element addition called two load helpers and one
store helper. Repeated range and storage checks, calls and conversions
between vectors and scalar words cost more than the arithmetic saved.
Integer pairs also incurred unnecessary reference counting. Byte XOR
amortized the overhead across 16 elements and already beat scalar Coil.

The compiler now checks compatible views and the full range before
entering a simple block loop. On this host the fast add loop uses an
indexed vector load, `vaddpd` with a memory operand and a vector store,
without a helper call. The checked loop handles a failed guard. The
compiler preserves numeric tuple ownership information and forwards
vectors through chained operations. In the local `add2` loop four
consecutive `vaddpd` instructions update the accumulators. Some lane
extractions remain.

Cranelift still processes 128 bits per group. Rust can process up to
512 bits per instruction on this host. The generated Coil loop also
reloads addresses from the stack and does more loop bookkeeping per
element. Width alone doesn't predict the gap. Before replacing a kernel,
test end-to-end applications on x86-64 and AArch64, including dispatch,
data conversion, rounding and special values. These tests do not cover
matrix multiplication or byte scans.

## Measurement details

- Linux x86-64, AMD EPYC 9V74, one logical CPU pinned with `taskset -c 2`,
  rustc 1.100.1, Coil revision `48c3481c`, release build with LTO disabled
  and 16 codegen units. Rust selected AVX-512. Cranelift used 128-bit
  groups. Results describe this shared host only.
- Each executable ran three times, changing which ran first. Each size
  had one warm-up and nine measured rounds per process. Reported values
  are medians of 27 per-element times from monotonic clocks. The optional
  JSON includes all samples in process order.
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

# Packed byte arrays

[#927](https://github.com/ardax-corp/coil-lang/issues/927): `Vec<byte>` and
`Vec<bool>` are stored one byte per element instead of one 8-byte word.

## Storage

`ObjArray` (`machine/src/memory/heap.rs`) holds `ArrayData::Words(Vector<Value>)`
or `ArrayData::Bytes(Vector<u8>)`. Nothing outside the type sees the raw vector:
callers use `len` / `get` / `iter` / `read_indexed` / `store_indexed` /
`push` / `insert` / `remove` / `pop`, or the byte copies `to_byte_vec` /
`write_bytes_at`. Fast paths that handle both storages read `words()` or
`bytes()`.

Byte storage is lossless: it only ever holds words whose raw value is
`0..=255`, and a read widens the byte back to that same word. A store that
does not fit (a larger int, a boxed value from a shared generic body, a heap
reference) unpacks the array to words first. Correctness therefore never
depends on the static element type: a mis-stamp only costs memory. Packed
arrays never hold references, so marking skips them.

Heap accounting: `GcSized::size` reports the storage size the heap has been
told about (`ObjArray::take_resize` / `Heap::account_array`), not the live
one, so a pack or unpack between accounting points can never underflow the
heap byte count at sweep.

Code that wants a word slice (the packed LA kernels' `elements_of`, `vload`)
must widen a packed array, never treat `words() == None` as "not an array":
#939 caught `~matrix([[34 as byte, …]])` reading packed rows as zeros.

## Construction stamp

`common::WORD_BYTE` (3) is an array element kind next to `WORD_POINTER`.
`MakeArrayK` with it packs the array (`set_elem_kind` → `pack`, which keeps
words if any element does not fit). The legacy `TagArrayKind` (stamping an
existing array; older archives only) does the same.

- Array literals: `emit_hir` stamps `MakeArrayK` with
  `layout::array_elem_stamp` (byte / bool → `WORD_BYTE`).
- `Vec::new` / `with_capacity`: `$bytes` thunk twins (next to the `$ptr`
  ones) make the empty array with `MakeArrayK WORD_BYTE` (then `reserve`);
  call sites pick them by static type, in every tier (the MIR tiers call the
  same thunk). `Vec::from` copies its source's storage and kind.
- Not stamped yet: array literals built directly in MIR (`MirAllocKind::Array`
  carries no element kind). They stay words.

Runtimes that predate `WORD_BYTE` ignore the stamp, so no archive bump.

## Byte paths

`string::to_bytes`, `read_to_end` and stream reads build or fill packed arrays
with one copy; writes and `from_bytes` take `to_byte_vec` (one copy when
packed). FFI `Bytes` (tag 15) and `ConstBytes` (tag 16, read-only) share
one path (`byte_arg_from_value` in `machine/src/ffi/call.rs`): a `string`
(`ConstBytes` only) is lent in place (its bytes never move or change; the
runtime roots in-flight FFI arguments until the call returns), and so is a packed
array, when the call has no callback closure (no coil code can run during the
call to grow, unpack or free it) and no other argument of the call is the
same array (so C sees no aliasing a copy would not have). Anything else (a
word-stored array, a byte tuple, an empty array) is copied in, and a
`Bytes` array copied back after the call; the array ends with the same
bytes either way. Packed arrays cross threads and channels as
`PortableValue::Bytes`.

## Measurements

Release build, `--auto-par off`, 4-core cloud box (run-to-run spread about
±10%).

| Change | Bench | Before | After |
|---|---|---|---|
| Storage kind + API (#937) | gc_int_vec, binary_trees_nohoist, nsieve, fib (15 interleaved runs) | main | within noise (-3% to -8%) |
| Compiler stamp (#939) | deflate 1 MiB round trip (`perf-checkup/benches/stdlib/b_defl.coil`), max RSS | 55 MB | 26 MB |
| Compiler stamp (#939) | same, compress / inflate / zlib inflate | 6.3 / 1.8 / 1.5 s | 6.1 / 1.5 / 1.3 s |
| Byte paths | same | — | RSS 26 MB, times within noise of the stamp row (compute bound) |
| FFI `ConstBytes` (coil-regex lends the subject, `PCRE2_NO_UTF_CHECK`) | `perf-checkup/benches/stdlib/b_rx.coil` (228 KB, 3,000 matches) find_all / split / replace_all, median of 5 | 1147 / 1114 / 1163 ms | 22 / 22 / 28 ms |
| same | captures_all `([a-z]+)@([a-z]+)\.com`, 144 KB, 3,000 rows | 420 ms | 35 ms |

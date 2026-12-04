# String table, `string::format`, and retiring `print`

## Goals

1. Archive a dedicated **string table**; `STRING` is an index (no inline `DATA` runs).
2. Virtual **`string`** module: `format`, `from_bytes`, `to_bytes` (text helpers also remain as `io` aliases).
3. Remove **`print`** / **`format`** keywords; write via `io::write` / `write_all` on `stdout()`.
4. Keep `FORMAT` (MIR `Format`) for compile-time-checked formatting (`%v` / `Show`).

## Archive

`ArchivedProgram` has `strings: Vec<String>`.  
MIR `String { idx }` is an index into that table.

## Runtime

- `Runtime` holds `program_strings`.
- MIR `String { idx }` interns `program_strings[idx]` (`coil_native_string`, cached per index).
- Runtime-built strings (`DynAdd` concat, `FORMAT`, `STRINGIFY`, `from_bytes`,
  thread-decoded strings) are **not** interned: `Heap::alloc_string` allocates
  them with a lazily computed, cached hash (`ObjString::hash_code`). String
  `==` compares content, and dict / field keys are interned on use
  (`intern_key` → `Heap::intern_ref`), so pointer identity only matters for
  intern-table keys.
- Concat appends in place (`memory/strbuf.rs`). Concat results are
  `StrData::Shared`: a prefix of a refcounted buffer with spare capacity.
  When the left operand ends at the buffer's claimed tail, the right operand
  is copied into the tail (claimed with a CAS, so steal-epoch workers stay
  disjoint) and the result shares the buffer. Otherwise both are copied into
  a new buffer with doubled capacity. `s = s + x` loops, `text::join` and
  `fmt::Buf` are amortized linear. Typed `+` lowers to `FORMAT "%s%s"`, so
  `FORMAT` with a leading `%s` takes the same path.
- `slice_bytes` of more than `INLINE_MAX` (30) bytes of a `Shared` string is
  a view `[start, start + len)` into its buffer instead of a copy, so
  `rest = slice(rest, i, rest.len())` loops are linear and a line or field of
  a file read costs no copy. A longer slice of any other string is copied into
  an exact-size shared buffer (so slices of it are views); a shorter one is an
  inline copy. Views are charged no buffer bytes: the strings that grew the
  buffer were. A view pins its whole buffer while it lives. A place that keeps
  a `string` past its body (a push, an index, field or static store, a new
  object's elements) stores `string_keep(s)` (host native 245, MIR pass
  `mir::string_keep`): a view that pins a buffer more than
  `KEEP_RETAIN_MAX` (8) times its length is compacted into a buffer of its
  own (in place when the frame owns it alone, else as a copy), so a field
  of a file read does not keep the file alive. The call takes the frame's
  owner of `s` and returns one of the result; native code tests the tag and
  `accounted` inline and calls only for a view. Not covered yet: a shared
  generic body's `T` stores and the map natives' key stores. `from_bytes` / `from_bytes_take` of at least `SLICEABLE_MIN` (4096)
  bytes make a `Shared` string (`StrData::sliceable`, one copy for the take
  form), since such strings (file reads) are the ones programs slice.
- Stdout/stderr `write`/`write_all` honor `Runtime::with_output` via a thread-local redirect (tests keep capturing).

## Language surface

```coil
use io::{stdout};
use io::sync::{write_all};
use string::{format, to_bytes};

write_all(stdout(), to_bytes(format("%i", n)));
let s = format("%s-%i", name, n);
```

- `string::format` is a compiler intrinsic (same rules as old `format` / `print` specs).
- The `io::{from_bytes,to_bytes}` aliases of the string natives were removed; `use io::{from_bytes}` is an error naming `string::`.
- Byte-offset helpers read the string in place (HostInvoke **139–143**,
  archive minor 31; `machine/src/str_bytes.rs`). Offsets are bytes, as
  `s.len()` is.

  | Function | Result |
  |---|---|
  | `byte_at(s, i) -> int` | Byte at `i`, or `-1` out of range |
  | `s[i] -> byte` | Byte at `i`; panics out of range (lowers to `byte_at`) |
  | `slice_bytes(s, start, end) -> Result<string, IoError>` | Offsets clamp to `[0, s.len()]`; `Err` inside a UTF-8 sequence |
  | `find_from(hay, needle, start) -> int` | First offset `>= start`, or `-1` |
  | `rfind(hay, needle) -> int` | Last offset, or `-1` |
  | `match_at(s, needle, at) -> bool` | `needle` occurs at `at` |

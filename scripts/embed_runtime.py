#!/usr/bin/env python3
"""Put the compiled runtimes into a `coil` binary.

    scripts/embed_runtime.py COIL CARRIED

CARRIED is what `COIL targets --write-runtime CARRIED` wrote: the runtime
written in Coil, compiled to MIR for this very `coil`, which otherwise
compiles it on its first run (`coil-runtime/src/bodies.rs`). It ends with
its own length and magic. It goes to the end of the file, or into a data
segment of a `coil.wasm`. Embedding twice is refused.
"""
import sys

MAGIC = b"COILMIR\x01"

# The two marks of `CARRIED` in bodies.rs; an address and a length follow.
MARKS = bytes.fromhex("434f494c5231725a")
PAGE = 1 << 16


def leb(n: int) -> bytes:
    out = bytearray()
    while n >= 0x80:
        out.append(n & 0x7F | 0x80)
        n >>= 7
    out.append(n)
    return bytes(out)


def signed_leb(n: int) -> bytes:
    """`n`, not negative, as a signed LEB128."""
    out = bytearray()
    while n >= 0x40:
        out.append(n & 0x7F | 0x80)
        n >>= 7
    out.append(n)
    return bytes(out)


def read_leb(data: bytes, at: int) -> tuple[int, int]:
    n = shift = 0
    while True:
        byte = data[at]
        at += 1
        n |= (byte & 0x7F) << shift
        shift += 7
        if byte < 0x80:
            return n, at


def into_module(module: bytes, carried: bytes) -> bytes:
    """`module` with `carried` in its memory, past what it starts with."""
    if module.count(MARKS) != 1:
        raise ValueError("it has no place for a runtime")
    at = module.index(MARKS) + len(MARKS)
    if module[at : at + 8] != bytes(8):
        raise ValueError("it already embeds a runtime")
    sections = []
    i = 8
    while i < len(module):
        kind = module[i]
        size, body = read_leb(module, i + 1)
        sections.append([kind, module[body : body + size]])
        i = body + size
    memory = next(s for s in sections if s[0] == 5)
    count, i = read_leb(memory[1], 0)
    flags, i = read_leb(memory[1], i)
    if count != 1 or flags != 0:
        raise ValueError("its memory is not one that grows freely")
    pages, i = read_leb(memory[1], i)
    base = pages * PAGE
    memory[1] = leb(1) + leb(0) + leb(pages + -(-len(carried) // PAGE))
    for section in sections:
        if section[0] == 11:
            count, i = read_leb(section[1], 0)
            data = section[1][i:].replace(MARKS + bytes(8), MARKS + base.to_bytes(4, "little") + len(carried).to_bytes(4, "little"))
            segment = b"\x00\x41" + signed_leb(base) + b"\x0b" + leb(len(carried)) + carried
            section[1] = leb(count + 1) + data + segment
        elif section[0] == 12:
            section[1] = leb(read_leb(section[1], 0)[0] + 1)
    return module[:8] + b"".join(bytes([kind]) + leb(len(body)) + body for kind, body in sections)


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__.strip().splitlines()[2].strip(), file=sys.stderr)
        return 2
    coil, carried = sys.argv[1:]
    with open(carried, "rb") as f:
        data = f.read()
    if data[-8:] != MAGIC:
        print(f"error: {carried} is not what `coil targets --write-runtime` writes", file=sys.stderr)
        return 1
    with open(coil, "rb") as f:
        whole = f.read()
    if whole[:4] == b"\0asm":
        try:
            whole = into_module(whole, data)
        except ValueError as e:
            print(f"error: {coil}: {e}", file=sys.stderr)
            return 1
        with open(coil, "wb") as f:
            f.write(whole)
    else:
        if whole[-8:] == MAGIC:
            print(f"error: {coil} already embeds a runtime", file=sys.stderr)
            return 1
        with open(coil, "ab") as f:
            f.write(data)
    print(f"embedded {carried} ({len(data)} bytes) in {coil}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

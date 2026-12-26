#!/usr/bin/env python3
"""Append the runtimes to a `coil` binary.

    scripts/embed_runtime.py COIL LIBCOIL [CARRIED]

CARRIED is what `COIL targets --write-runtime CARRIED` wrote: the runtime
written in Coil, compiled to MIR for this very `coil`, which otherwise
compiles it on its first run (`package_app/coil_runtime.rs`). It goes
first; it ends with its own length and magic.

LIBCOIL is the Rust runtime library. `coil package --runtime rust` then links AOT executables without a `libcoil.a` beside
it: it writes the embedded copy to its cache on first use
(`package_app::embedded_runtime`). Layout after the binary: the library,
its length (u64 little-endian), then the 8-byte magic `COILRT\\x00\\x01`.
Embedding twice is refused.
"""
import struct
import sys

MAGIC = b"COILRT\x00\x01"
CARRIED_MAGIC = b"COILMIR\x01"


def main() -> int:
    if len(sys.argv) not in (3, 4):
        print(__doc__.strip().splitlines()[2].strip(), file=sys.stderr)
        return 2
    coil, lib = sys.argv[1], sys.argv[2]
    carried = b""
    if len(sys.argv) == 4:
        with open(sys.argv[3], "rb") as f:
            carried = f.read()
        if carried[-8:] != CARRIED_MAGIC:
            print(f"error: {sys.argv[3]} is not what `coil targets --write-runtime` writes", file=sys.stderr)
            return 1
    with open(coil, "rb") as f:
        f.seek(0, 2)
        if f.tell() >= 16:
            f.seek(-8, 2)
            if f.read(8) == MAGIC:
                print(f"error: {coil} already embeds a runtime", file=sys.stderr)
                return 1
    with open(lib, "rb") as f:
        data = f.read()
    with open(coil, "ab") as f:
        f.write(carried)
        f.write(data)
        f.write(struct.pack("<Q", len(data)))
        f.write(MAGIC)
    if carried:
        print(f"embedded {sys.argv[3]} ({len(carried)} bytes) in {coil}")
    print(f"embedded {lib} ({len(data)} bytes) in {coil}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

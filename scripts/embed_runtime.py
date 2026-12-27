#!/usr/bin/env python3
"""Append the compiled runtime to a `coil` binary.

    scripts/embed_runtime.py COIL CARRIED

CARRIED is what `COIL targets --write-runtime CARRIED` wrote: the runtime
written in Coil, compiled to MIR for this very `coil`, which otherwise
compiles it on its first run (`package_app/coil_runtime.rs`). It ends with
its own length and magic. Embedding twice is refused.
"""
import sys

MAGIC = b"COILMIR\x01"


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
        f.seek(0, 2)
        if f.tell() >= 16:
            f.seek(-8, 2)
            if f.read(8) == MAGIC:
                print(f"error: {coil} already embeds a runtime", file=sys.stderr)
                return 1
    with open(coil, "ab") as f:
        f.write(data)
    print(f"embedded {carried} ({len(data)} bytes) in {coil}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

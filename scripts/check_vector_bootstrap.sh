#!/usr/bin/env bash
# Linux x86-64. Use the bootstrap archive from the build under test.
set -euo pipefail
archive=${1:?pass the path to libcoil_bootstrap.a}
tmp=$(mktemp -d)
trap 'rm -f "$tmp/probe"; rmdir "$tmp"' EXIT
"${CC:-cc}" -std=c11 -Wall -Wextra -Werror "$(dirname "$0")/vector_bootstrap_probe.c" "$archive" -o "$tmp/probe"
"$tmp/probe"
symbols=$(nm -u "$tmp/probe" "$(dirname "$archive")/coil_vectors.o")
if grep -E 'U (coil_|__rust_|rust_eh_personality)' <<<"$symbols"; then
    echo "unexpected runtime imports in the standalone vector core" >&2
    exit 1
fi

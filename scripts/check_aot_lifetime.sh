#!/usr/bin/env bash
# Run from the repo root with a matching CLI and target kit. Example:
# scripts/check_aot_lifetime.sh aarch64-unknown-linux-musl target/release/coil ../coil-stdlib/src qemu-aarch64
set -euo pipefail
triple=${1:?target triple}
coil=${2:?path to coil}
root=${3:?stdlib root}
shift 3
runner=("$@")
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

package() {
    "$coil" package --target "$triple" --memory rc --no-build-cache --root "$root" "$1" -o "$tmp/app"
}

check() {
    COIL_MAX_WORKER_THREADS=1 "${runner[@]}" "$tmp/app" >"$tmp/out" 2>"$tmp/err" || {
        cat "$tmp/err" >&2
        exit 1
    }
    printf '%s\n' "$1" | diff -u - "$tmp/out"
}

cp tests/aot_lifetime.coil.in "$tmp/lifetime.coil"
package "$tmp/lifetime.coil"
check 'ring:ring377:2'

# A nested drop claims the child, resurrects it and triggers collection.
# The abandoned generator runs its defer exactly once.
cp tests/aot_pending.coil.in "$tmp/pending.coil"
package "$tmp/pending.coil"
check '1234/2'

package tests/mem/cycle_roots.coil
check $'held 15\ndrops 7'

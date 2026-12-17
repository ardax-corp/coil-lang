#!/usr/bin/env bash
# Native MIR only. A task wait still lacks a complete tracing contract.
set -euo pipefail
coil=${CARGO_TARGET_DIR:-target}/release/coil
export COIL_NO_FIBERS=1 COIL_ROOT_PARITY=report
unset COIL_ROOT_SNAPSHOT_MAX
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export XDG_CACHE_HOME=$tmp/cache
args=(scripts/trace_roots.coil --root "${1:-.deps/coil-stdlib/src}" --memory gc --auto-par off --fold-calls off --no-build-cache)
check() {
    "$@" >"$tmp/out" 2>"$tmp/err"
    grep -Eq '^kept [1-9][0-9]*$' "$tmp/out"
    grep -Eq '^coil roots: gc parked-mir frames=1 words=[1-9][0-9]*$' "$tmp/err"
    grep -Eq '^coil roots: gc complete source=snapshot .*parity=ok$' "$tmp/err"
}
check "$coil" --mir "${args[@]}"
check "$coil" --mir -O0 "${args[@]}"
"$coil" compile "${args[@]}" -o "$tmp/park.ccoil"
check "$coil" run --mir --no-build-cache "$tmp/park.ccoil"
COIL_ROOT_SNAPSHOT_MAX=0 "$coil" --mir "${args[@]}" >"$tmp/out" 2>"$tmp/err"
grep -qx 'kept 0' "$tmp/out"
grep -Eq '^coil roots: gc incomplete source=snapshot .*retain-all$' "$tmp/err"

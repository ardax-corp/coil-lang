#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
coil=${COIL:-target/release/coil}
root=${STDLIB:-../coil-stdlib/src}
check() {
    local mode=$1 file=$2 expected=$3 actual
    shift 3
    actual=$("$coil" --root "$root" --fold-calls off --memory "$mode" "$@" "examples/memory-demo/$file.coil")
    printf '%s\n%s\n' "[$mode $file $*]" "$actual"
    if [[ "$actual" != "$expected" ]]; then
        printf 'Expected\n%s\n' "$expected" >&2
        exit 1
    fi
}
check rc builtin $'sum 8128\nheap bytes reclaimed'
check arena builtin $'sum 8128\nheap bytes still charged'
if [[ ${1:-} == --builtin-only ]]; then exit 0; fi
for engine in native mir; do
    args=(--allow-memory)
    if [[ $engine == mir ]]; then args+=(--mir); fi
    check bump custom $'sum 16129\nreleased slots available\nsecond list advanced cursor' "${args[@]}"
    check recycle custom $'sum 16129\nreleased slots available\nsecond list reused slots' "${args[@]}"
done

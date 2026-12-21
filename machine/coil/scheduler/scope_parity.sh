#!/usr/bin/env bash
# Opt-in Linux integration. Pass a directory with the patched CLI and matching libcoil.a.
set -euo pipefail
bin=$(realpath "${1:?pass the strict compiler directory}")
shift
src=$(cd "$(dirname "$0")" && pwd)
cd "$src/../../.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cc -std=c11 -O2 -Wall -Wextra -Werror -c "$src/context.c" -o "$tmp/context.o"
ar rcs "$tmp/libcontext.a" "$tmp/context.o"
export COIL_RT_LIB="$bin/libcoil.a"
python3 scripts/scheduler_parity.py --bin "$bin" --typed-scopes \
    --context-lib "$tmp/libcontext.a" --flag=--allow-write --flag=--allow-exit "$@"

# Former converter unit tests, now checked through the strict package CLI.
reject() {
    sed "$1" "$src/scope_vector.coil.in" > "$tmp/invalid.coil"
    if COIL_EXPERIMENTAL_SCOPES=1 COIL_RT_LIB="$tmp/missing.a" \
        "$bin/coil" package --runtime-free --no-build-cache --root "$src" \
        --allow-write --allow-exit --allow-dload context --dload-trusted context \
        --link-static "context=$tmp/libcontext.a" "$tmp/invalid.coil" -o "$tmp/invalid" \
        > "$tmp/error" 2>&1 || ! grep -Fq "strict task scope: $2" "$tmp/error"; then
        cat "$tmp/error" >&2
        echo "missing strict rejection for $1" >&2
        exit 1
    fi
}
reject 's/let x = match/let again = a.join().unwrap_or(0); let x = match/' 'task already consumed'
reject 's/let x = match/let alias = a; let x = match/' 'task handle escaped'
reject 's/use (values)/use (mut values)/' 'borrowed'
reject 's/Result::Err(_)/Result::Err(error)/' 'expected unwrap_or or match ignoring TaskError'
echo 'strict duplicate join, alias, borrow and observable error rejections passed'

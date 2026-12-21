#!/usr/bin/env bash
# Local integration control. Pass the strict integration build of coil.
set -euo pipefail
coil=$(realpath "${1:?pass the path to the strict coil executable}")
src=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
export COIL_RT_LIB="$tmp/missing.a"
cc -std=c11 -O2 -Wall -Wextra -Werror -c "$src/context.c" -o context.o
ar rcs libcontext.a context.o
package() {
    local app=$1
    local source="$src/$app.coil"
    if [[ -f "$source.in" ]]; then
        cp "$source.in" "$tmp/$app.coil"
        source="$tmp/$app.coil"
    fi
    shift
    "$coil" package --runtime-free --no-build-cache --strip-symbols none \
        --root "$src" --allow-exit --allow-write --fold-calls off \
        --link-arg="-Wl,-Map,$tmp/$app.map" "$@" "$source" -o "$app"
    nm "$app" > "$app.symbols"
    readelf -d "$app" > "$app.dynamic"
    grep -q coil_bootstrap_rf_main "$app.symbols"
    if grep -Ei 'libcoil|coil_bootstrap_primitive|rust_begin_unwind|\.rlib\b|coil_rt_|__rust_|rust_eh_personality' "$app."{map,symbols,dynamic}; then
        exit 1
    fi
    timeout 10 env -i "./$app" > "$app.out"
}
package plain
printf plain | cmp - plain.out
if grep -E 'coil_task_entry|coil_exchange_roots|context_(bind|new|free|replace|retire|dispose|read|write|self)|swapcontext|makecontext|libcontext\.a' plain.{map,symbols}; then
    exit 1
fi
provider=(--allow-dload context --dload-trusted context --link-static "context=$tmp/libcontext.a")
package smoke "${provider[@]}"
grep -q swapcontext smoke.symbols
grep -q ' T coil_task_entry$' smoke.symbols
nm -u context.o > context.imports
grep -q ' U coil_task_entry$' context.imports
if grep -q coil_bootstrap_rf_main context.imports; then
    exit 1
fi
printf 'abrAB!' | cmp - smoke.out
package reactor_probe "${provider[@]}"
for symbol in pipe2 poll read write close swapcontext; do
    grep -Eq " U $symbol(@|$)" reactor_probe.symbols
done
# The existing strict stdout adapter also imports poll for POLLOUT.
if grep -Eq ' U pipe2(@|$)' plain.symbols smoke.symbols; then
    exit 1
fi
# Each wait starts, yields to the producer, drops one guard and returns.
printf 'abDr%.0s' {1..9} > expected
printf '!' >> expected
cmp expected reactor_probe.out
COIL_EXPERIMENTAL_SCOPES=1 package socket_probe "${provider[@]}"
for symbol in poll socketpair swapcontext; do
    grep -Eq " U $symbol(@|$)" socket_probe.symbols
done
grep -q ' T coil_task_entry$' socket_probe.symbols
printf socket | cmp - socket_probe.out
COIL_EXPERIMENTAL_SCOPES=1 package stream_probe "${provider[@]}"
for symbol in recv socketpair sendto shutdown memmove __errno_location poll swapcontext; do
    grep -Eq " U $symbol(@|$)" stream_probe.symbols
done
printf streams | cmp - stream_probe.out
# Inject EINTR in recv and poll. Count stack-local views, sockets and provider frees.
cc -std=c11 -O2 -Wall -Wextra -Werror -DTRACK_STREAM -c "$src/probe_alloc.c" -o stream_alloc.o
cc -std=c11 -O2 -Wall -Wextra -Werror -c "$src/probe_stream.c" -o probe_stream.o
COIL_EXPERIMENTAL_SCOPES=1 package stream_probe "${provider[@]}" \
    --link-arg="$tmp/stream_alloc.o" --link-arg="$tmp/probe_stream.o" \
    --link-arg=-Wl,--wrap=context_new,--wrap=mmap,--wrap=calloc,--wrap=free \
    --link-arg=-Wl,--wrap=recv,--wrap=poll,--wrap=socketpair,--wrap=close,--wrap=rf_open_view,--wrap=rf_close_view
printf streams | cmp - stream_probe.out
# Real IPv4 loopback peer. Only the connect timeout case masks readiness.
cc -std=c11 -O2 -Wall -Wextra -Werror -c "$src/probe_tcp.c" -o probe_tcp.o
COIL_EXPERIMENTAL_SCOPES=1 package tcp_probe "${provider[@]}" \
    --link-arg="$tmp/probe_tcp.o" --link-arg="$tmp/stream_alloc.o" \
    --link-arg=-Wl,--wrap=context_new,--wrap=mmap,--wrap=calloc,--wrap=free \
    --link-arg=-Wl,--wrap=socket,--wrap=connect,--wrap=poll,--wrap=close,--wrap=getsockopt,--wrap=send
for symbol in socket connect getsockopt send poll close swapcontext; do
    grep -Eq " U $symbol(@|$)" tcp_probe.symbols
done
printf tcp | cmp - tcp_probe.out
package batch_probe "${provider[@]}"
for symbol in poll clock_gettime pipe2 swapcontext; do
    grep -Eq " U $symbol(@|$)" batch_probe.symbols
done
printf 'batch!' | cmp - batch_probe.out
package join_probe "${provider[@]}"
printf 'BCADjoined!' | cmp - join_probe.out
# Repeat with a failed stack mapping and audit all descriptor/payload frees.
cc -std=c11 -O2 -Wall -Wextra -Werror -c "$src/probe_alloc.c" -o probe_alloc.o
package join_probe "${provider[@]}" --link-arg="$tmp/probe_alloc.o" \
    --link-arg=-Wl,--wrap=context_new,--wrap=mmap,--wrap=calloc,--wrap=free
printf 'BCADjoined!' | cmp - join_probe.out
# Cancel one child before dispatch. Drain a sibling's unobserved text error.
cc -std=c11 -O2 -Wall -Wextra -Werror -DTRACK_OUTCOME -c "$src/probe_alloc.c" -o outcome_alloc.o
COIL_EXPERIMENTAL_SCOPES=1 package outcome_probe "${provider[@]}" --link-arg="$tmp/outcome_alloc.o" \
    --link-arg=-Wl,--wrap=context_new,--wrap=context_replace,--wrap=mmap,--wrap=calloc,--wrap=free
printf cancelled | cmp - outcome_probe.out
# Shared integer fields live in one record until the last descendant drains.
cc -std=c11 -O2 -Wall -Wextra -Werror -DTRACK_SHARED -c "$src/probe_alloc.c" -o shared_alloc.o
COIL_EXPERIMENTAL_SCOPES=1 package scope_shared "${provider[@]}" --link-arg="$tmp/shared_alloc.o" \
    --link-arg=-Wl,--wrap=context_new,--wrap=mmap,--wrap=calloc,--wrap=free
cmp "$src/scope_shared.expected" scope_shared.out
# Cancel a shared-capture child before its first dispatch; the record keeps its value.
cc -std=c11 -O2 -Wall -Wextra -Werror -DTRACK_SHARED_CANCEL -c "$src/probe_alloc.c" -o shared_cancel_alloc.o
COIL_EXPERIMENTAL_SCOPES=1 package scope_shared_cancel "${provider[@]}" --link-arg="$tmp/shared_cancel_alloc.o" \
    --link-arg=-Wl,--wrap=context_new,--wrap=mmap,--wrap=calloc,--wrap=free
cmp "$src/scope_shared_cancel.expected" scope_shared_cancel.out
for seed in $(seq 1 50); do
    env -i MALLOC_PERTURB_="$seed" ./scope_shared > scope_shared.out
    cmp "$src/scope_shared.expected" scope_shared.out
    env -i MALLOC_PERTURB_="$seed" ./scope_shared_cancel > scope_shared_cancel.out
    cmp "$src/scope_shared_cancel.expected" scope_shared_cancel.out
done
# A failed spawn of a shared-capture child releases its own descriptor and
# packet, takes no record ownership and stops at the fatal launch exit.
cc -std=c11 -O2 -Wall -Wextra -Werror -DTRACK_SHARED_FAIL -c "$src/probe_alloc.c" -o shared_fail_alloc.o
cp "$src/scope_shared_cancel.coil.in" scope_shared_fail.coil
COIL_EXPERIMENTAL_SCOPES=1 "$coil" package --runtime-free --no-build-cache --strip-symbols none \
    --root "$src" --allow-exit --allow-write --fold-calls off "${provider[@]}" \
    --link-arg="$tmp/shared_fail_alloc.o" \
    --link-arg=-Wl,--wrap=context_new,--wrap=mmap,--wrap=calloc,--wrap=free \
    scope_shared_fail.coil -o scope_shared_fail
status=0
timeout 10 env -i ./scope_shared_fail > scope_shared_fail.out || status=$?
[[ $status == 83 && ! -s scope_shared_fail.out ]]
# The failing sibling owns the first error until the scope drains its subtree.
cc -std=c11 -O2 -Wall -Wextra -Werror -DTRACK_FAILURE -c "$src/probe_alloc.c" -o failure_alloc.o
COIL_EXPERIMENTAL_SCOPES=1 package scope_failure "${provider[@]}" --link-arg="$tmp/failure_alloc.o" \
    --link-arg=-Wl,--wrap=context_new,--wrap=mmap,--wrap=calloc,--wrap=free
cmp "$src/scope_failure.expected" scope_failure.out
echo 'strict scheduler, joins, spawn failure, socket, stream, TCP, shared captures, outcome, panic, reactor and plain controls passed'

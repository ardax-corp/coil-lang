#!/usr/bin/env bash
# Native MIR only. Direct condition waits include the notification-to-dispatch interval.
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
# Two parked calls, then one, then neither. An extra collection between
# resumes must still keep the second generator's local alive.
args[0]=scripts/trace_parked_generators.coil
"$coil" --mir "${args[@]}" >"$tmp/out" 2>"$tmp/err"
grep -Eq '^kept [1-9][0-9]* [1-9][0-9]* [1-9][0-9]*$' "$tmp/out"
sed -n 's/^coil roots: gc parked-mir frames=\([0-9]*\) words=.*/\1/p' "$tmp/err" >"$tmp/got"
printf '2\n1\n0\n' | diff -u - "$tmp/got"
echo "native parked MIR retains suspended words and sweeps garbage"
args[0]=scripts/trace_parked_wait.coil
wait_check() {
    "$@" >"$tmp/out" 2>"$tmp/err"
    grep -Eq '^kept [1-9][0-9]* [1-9][0-9]* 0$' "$tmp/out"
    test "$(grep -Ec '^coil roots: gc parked-mir frames=1 words=[1-9][0-9]*$' "$tmp/err")" = 2
    test "$(grep -Ec '^coil roots: gc complete source=snapshot .*task=1 .*parity=ok$' "$tmp/err")" = 2
    grep -qx 'coil roots: gc incomplete source=parked-frames retain-all' "$tmp/err"
}
wait_check "$coil" --mir "${args[@]}"
wait_check "$coil" --mir -O0 "${args[@]}"
"$coil" compile "${args[@]}" -o "$tmp/wait.ccoil"
wait_check "$coil" run --mir --no-build-cache "$tmp/wait.ccoil"
COIL_ROOT_SNAPSHOT_MAX=0 "$coil" --mir "${args[@]}" >"$tmp/out" 2>"$tmp/err"
grep -qx 'kept 0 0 0' "$tmp/out"
grep -Eq '^coil roots: gc incomplete source=snapshot .* retain-all$' "$tmp/err"
if grep -q '^coil roots: gc complete ' "$tmp/err"; then exit 1; fi
echo "blocked and notified task traced, cancellation retains all"
args[0]=scripts/trace_parked_set.coil
set_check() {
    "$@" >"$tmp/out" 2>"$tmp/err"
    grep -Eq '^set( [1-9][0-9]*){5}$' "$tmp/out"
    test "$(grep -Ec '^coil roots: gc parked-mir frames=2 words=[1-9][0-9]*$' "$tmp/err")" = 5
    test "$(grep -Ec '^coil roots: gc complete source=snapshot .*task=2 .*parity=ok$' "$tmp/err")" = 5
    if grep -q '^coil roots: gc incomplete ' "$tmp/err"; then exit 1; fi
}
set_check "$coil" --mir "${args[@]}"
set_check "$coil" --mir -O0 "${args[@]}"
"$coil" compile "${args[@]}" -o "$tmp/set.ccoil"
set_check "$coil" run --mir --no-build-cache "$tmp/set.ccoil"
echo "two blocked tasks survive independent and shared-condition re-parking"
args[0]=scripts/trace_parked_join.coil
join_check() {
    "$@" >"$tmp/out" 2>"$tmp/err"
    grep -Eq '^joined [1-9][0-9]* [1-9][0-9]*$' "$tmp/out"
    grep -Eq '^joined [1-9][0-9]* 0$' "$tmp/out"
    test "$(grep -Ec '^coil roots: gc complete source=snapshot .*task=2 .*parity=ok$' "$tmp/err")" = 3
    test "$(grep -cx 'coil roots: gc incomplete source=parked-frames retain-all' "$tmp/err")" = 1
}
join_check "$coil" --mir "${args[@]}"
join_check "$coil" --mir -O0 "${args[@]}"
"$coil" compile "${args[@]}" -o "$tmp/join.ccoil"
join_check "$coil" run --mir --no-build-cache "$tmp/join.ccoil"
echo "blocked sibling join traced, cancelled join retains all"
args[0]=scripts/trace_ready_join.coil
ready_join_check() {
    "$@" >"$tmp/out" 2>"$tmp/err"
    # A status check alone cannot distinguish a complete census from
    # retain-all. Compare the no-ring run with 200 rings (four ints each).
    awk '
        NR == 1 { baseline = $3 }
        NR <= 2 && $0 !~ /^result 96 [0-9]+$/ { exit 1 }
        NR == 2 && $3 < baseline + 200 * 4 * 8 { exit 1 }
        NR == 3 && $0 != "result 0 0" { exit 1 }
        END { if (NR != 3) exit 1 }
    ' "$tmp/out"
    test "$(grep -Ec '^coil roots: gc parked-mir frames=1 words=[1-9][0-9]*$' "$tmp/err")" = 2
    test "$(grep -Ec '^coil roots: gc complete source=snapshot .*task=2 .*parity=ok$' "$tmp/err")" = 2
    test "$(grep -cx 'coil roots: gc incomplete source=parked-frames retain-all' "$tmp/err")" = 1
}
for opt in -O0 -O2; do
    ready_join_check "$coil" --mir "$opt" "${args[@]}"
    "$coil" compile "$opt" "${args[@]}" -o "$tmp/ready.ccoil"
    ready_join_check "$coil" run --mir --no-build-cache "$tmp/ready.ccoil"
done
COIL_ROOT_SNAPSHOT_MAX=0 "$coil" --mir "${args[@]}" >"$tmp/out" 2>"$tmp/err"
printf 'result 96 0\nresult 96 0\nresult 0 0\n' | diff -u - "$tmp/out"
grep -Eq '^coil roots: gc incomplete source=snapshot .* retain-all$' "$tmp/err"
if grep -q '^coil roots: gc complete ' "$tmp/err"; then exit 1; fi
echo "successful sibling join retains the managed result, cancellation revokes the receipt"
args[0]=scripts/trace_joiners.coil
joiners_check() {
    "$@" >"$tmp/out" 2>"$tmp/err"
    grep -Eq '^siblings 96 104 [1-9][0-9]*$' "$tmp/out"
    grep -qx 'siblings 0 104 0' "$tmp/out"
    test "$(grep -Ec '^coil roots: gc complete source=snapshot .*task=3 .*parity=ok$' "$tmp/err")" = 1
    test "$(grep -cx 'coil roots: gc incomplete source=parked-frames retain-all' "$tmp/err")" = 1
    test "$(grep -Ec '^coil roots: gc parked-mir frames=2 words=[1-9][0-9]*$' "$tmp/err")" = 1
    # Two joiners plus the completed sibling require three task records.
    COIL_ROOT_SNAPSHOT_MAX=2 "$@" >"$tmp/out" 2>"$tmp/err"
    grep -Eq '^coil roots: gc incomplete source=snapshot .*task=2 .*retain-all$' "$tmp/err"
    printf 'siblings 96 104 0\nsiblings 0 104 0\n' | diff -u - "$tmp/out"
    if grep -q '^coil roots: gc complete ' "$tmp/err"; then exit 1; fi
}
for opt in -O0 -O2; do
    joiners_check "$coil" --mir "$opt" "${args[@]}"
    "$coil" compile "$opt" "${args[@]}" -o "$tmp/joiners.ccoil"
    joiners_check "$coil" run --mir --no-build-cache "$tmp/joiners.ccoil"
done
echo "all ready siblings retain the shared result, cancellation and partial publication retain all"
args[0]=scripts/trace_parked_pair.coil
pair_check() {
    "$@" >"$tmp/out" 2>"$tmp/err"
    awk '
        NR == 1 && ($1 != "bytes" || $2 < 6400 || $3 < 6400 || $4 < 6400) { exit 1 }
        NR == 2 && $0 != "428360" { exit 1 }
        END { if (NR != 2) exit 1 }
    ' "$tmp/out"
    test "$(grep -Ec '^coil roots: gc complete source=snapshot .*task=1 .*parity=ok$' "$tmp/err")" = 3
    local -a sizes=()
    while read -r size; do sizes+=("$size"); done < <(sed -n 's/^coil roots: gc parked-mir frames=2 words=\([1-9][0-9]*\)$/\1/p' "$tmp/err")
    test "${#sizes[@]}" = 3
    test "${sizes[0]}" = "${sizes[1]}"
    # A budget below the smallest inventory must reject all attempts.
    local limit=${sizes[0]}
    if (( sizes[2] < limit )); then limit=${sizes[2]}; fi
    COIL_ROOT_SNAPSHOT_MAX=$((limit - 1)) "$@" >"$tmp/out" 2>"$tmp/err"
    printf 'bytes 0 0 0\n428360\n' | diff -u - "$tmp/out"
    test "$(grep -cx 'coil roots: gc incomplete source=parked-task retain-all' "$tmp/err")" = 3
    if grep -q '^coil roots: gc complete ' "$tmp/err"; then exit 1; fi
}
for opt in -O0 -O2; do
    pair_check "$coil" --mir "$opt" "${args[@]}"
    "$coil" compile "$opt" "${args[@]}" -o "$tmp/pair.ccoil"
    pair_check "$coil" run --mir --no-build-cache "$tmp/pair.ccoil"
done
# The scheduler delivers a status. The channel's typed buffer owns the
# payload until the receiver takes it, including the ready interval.
sed -e 's/Channel<int>/Channel<Item>/g' -e 's/Ok(v) => v,/Ok(v) => v.n,/' \
    -e 's/ch.send(2)/ch.send(new Item(2, 3, 4, 5, 6))/' \
    -e 's/ch.send(3)/ch.send(new Item(3, 3, 4, 5, 6))/' \
    scripts/trace_parked_pair.coil >"$tmp/managed.coil"
args[0]="$tmp/managed.coil"
for opt in -O0 -O2; do
    pair_check "$coil" --mir "$opt" "${args[@]}"
    "$coil" compile "$opt" "${args[@]}" -o "$tmp/managed.ccoil"
    pair_check "$coil" run --mir --no-build-cache "$tmp/managed.ccoil"
done
echo "channel waiter and generator traced across notification and repark, short census retains all"
# A cancel between the signal and dispatch revokes the pair. There is
# no receiver for a second send. Check recovery after scope cleanup.
awk '/let _ = ch.send\(3\);/ { next }
     { print }
     /let _ = ch.send\(2\);/ { print "        t.cancel();" }' \
    scripts/trace_parked_pair.coil >"$tmp/cancel_pair.coil"
for name in parked_wait parked_join ready_join joiners cancel_pair; do
    src="scripts/trace_$name.coil"
    if [[ $name == cancel_pair ]]; then src="$tmp/cancel_pair.coil"; fi
    {
        sed '$d' "$src"
        echo '    garbage();'
        echo '    let _ = println(format("recovered %i", collect()));'
        echo '}'
    } >"$tmp/recovery.coil"
    args[0]="$tmp/recovery.coil"
    for opt in -O0 -O2; do
        "$coil" --mir "$opt" "${args[@]}" >"$tmp/out" 2>"$tmp/err"
        grep -Eq '^coil roots: gc incomplete source=parked-(task|frames) retain-all$' "$tmp/err"
        if [[ $name == cancel_pair ]]; then
            awk 'NR == 1 && ($1 != "bytes" || $2 < 6400 || $3 != 0) { exit 1 }
                 NR == 2 && $0 != "-1" { exit 1 }' "$tmp/out"
            grep -qx 'coil roots: gc incomplete source=parked-task retain-all' "$tmp/err"
        fi
        awk 'END { if ($1 != "recovered" || $2 < 6400) exit 1 }' "$tmp/out"
        grep '^coil roots: gc ' "$tmp/err" | tail -1 | grep -Eq '^coil roots: gc complete source=snapshot .*parity=ok$'
    done
done
echo "cancelled waits retain all until cleanup and collect again afterwards"
args[0]=scripts/trace_active_generator.coil
active_check() {
    "$@" >"$tmp/out" 2>"$tmp/err"
    awk 'NR != 1 || $1 != "active" || $2 < 6400 || $3 < 6400 { exit 1 } END { if (NR != 1) exit 1 }' "$tmp/out"
    local words parked total
    words=$(sed -n 's/^coil roots: active MIR generators=2 contexts=3 words=\([1-9][0-9]*\)$/\1/p' "$tmp/err" | sort -u)
    parked=$(sed -n 's/^coil roots: gc parked-mir frames=1 words=\([1-9][0-9]*\)$/\1/p' "$tmp/err")
    [[ $words =~ ^[1-9][0-9]*$ && $parked =~ ^[1-9][0-9]*$ ]]
    total=$((words + parked))
    test "$(grep -Ec '^coil roots: gc complete source=snapshot host=2 .*parity=ok$' "$tmp/err")" = 2
    COIL_ROOT_SNAPSHOT_MAX=$total "$@" >"$tmp/out" 2>"$tmp/err"
    awk 'NR != 1 || $1 != "active" || $2 < 6400 || $3 < 6400 { exit 1 } END { if (NR != 1) exit 1 }' "$tmp/out"
    # A one-word shortfall must reject only the combined census.
    COIL_ROOT_SNAPSHOT_MAX=$((total - 1)) "$@" >"$tmp/out" 2>"$tmp/err"
    awk 'NR != 1 || $1 != "active" || $2 < 6400 || $3 != 0 { exit 1 } END { if (NR != 1) exit 1 }' "$tmp/out"
    test "$(grep -cx 'coil roots: gc incomplete source=active-generator retain-all' "$tmp/err")" = 1
    COIL_ROOT_SNAPSHOT_MAX=$((words - 1)) "$@" >"$tmp/out" 2>"$tmp/err"
    grep -qx 'active 0 0' "$tmp/out"
    test "$(grep -cx 'coil roots: gc incomplete source=active-generator retain-all' "$tmp/err")" = 2
    if grep -q '^coil roots: gc complete ' "$tmp/err"; then exit 1; fi
}
for opt in -O0 -O2; do
    active_check "$coil" --mir "$opt" "${args[@]}"
    "$coil" compile "$opt" "${args[@]}" -o "$tmp/active.ccoil"
    active_check "$coil" run --mir --no-build-cache "$tmp/active.ccoil"
done
echo "active delegation traced, independent yield traced, short combined budget retains all"

# Run exactly the same chain with the inferred leaf declared after
# its caller. A stale forward type makes the caller's MIR opaque.
awk '
    /^gen fn leaf\(/ { moving = 1 }
    moving { leaf = leaf $0 ORS; if ($0 == "}") moving = 0; next }
    /^fn main\(/ { printf "%s\n", leaf }
    { print }
' scripts/trace_active_generator.coil >"$tmp/forward.coil"
args[0]="$tmp/forward.coil"
for opt in -O0 -O2; do
    active_check "$coil" --mir "$opt" "${args[@]}"
    "$coil" compile "$opt" "${args[@]}" -o "$tmp/forward.ccoil"
    active_check "$coil" run --mir --no-build-cache "$tmp/forward.ccoil"
done
echo "forward generator delegation carries concrete frame types through the archive"

# Import a wrapper whose inferred delegate is declared later in the
# same module. Read both counts from that module's statics.
sed '/^fn main()/,$d' "$tmp/forward.coil" >"$tmp/delegates.coil"
cat >>"$tmp/delegates.coil" <<'COIL'
fn count() -> int { return freed; }
fn other_count() -> int { return combined; }
COIL
{
    echo 'use delegates::{outer, spare, count, other_count};'
    sed -n '/^use /p' "$tmp/forward.coil"
    sed -n '/^fn main()/,$p' "$tmp/forward.coil" | sed 's/freed, combined/count(), other_count()/'
} >"$tmp/importer.coil"
args[0]="$tmp/importer.coil"
args+=(--root "$tmp")
for opt in -O0 -O2; do
    active_check "$coil" --mir "$opt" "${args[@]}"
    "$coil" compile "$opt" "${args[@]}" -o "$tmp/importer.ccoil"
    active_check "$coil" run --mir --no-build-cache "$tmp/importer.ccoil"
done
echo "imported forward generator delegation carries concrete frame types through the archive"

# The two callers precede an inferred generic leaf and disagree on T.
# Its active string instantiation needs concrete root publication.
args[0]=scripts/trace_generic_delegation.coil
generic_check() {
    "$@" >"$tmp/out" 2>"$tmp/err"
    grep -Eq '^two [1-9][0-9]*$' "$tmp/out"
    grep -Eq '^coil roots: gc complete source=snapshot host=2 .*parity=ok$' "$tmp/err"
    local words
    words=$(sed -n 's/^coil roots: active MIR generators=2 contexts=3 words=\([1-9][0-9]*\)$/\1/p' "$tmp/err")
    [[ $words =~ ^[1-9][0-9]*$ ]]
    COIL_ROOT_SNAPSHOT_MAX=$((words - 1)) "$@" >"$tmp/out" 2>"$tmp/err"
    grep -qx 'two 0' "$tmp/out"
    grep -qx 'coil roots: gc incomplete source=active-generator retain-all' "$tmp/err"
    if grep -q '^coil roots: gc complete ' "$tmp/err"; then exit 1; fi
}
for opt in -O0 -O2; do
    generic_check "$coil" --mir "$opt" "${args[@]}"
    "$coil" compile "$opt" "${args[@]}" -o "$tmp/generic.ccoil"
    generic_check "$coil" run --mir --no-build-cache "$tmp/generic.ccoil"
done
echo "inferred generic delegation traces the active instantiation"

# The module resolves leaf by its qualified name, but its clone plan
# uses the source name. Neither call may fall back to the erased body.
sed '/^fn main()/,$d' scripts/trace_generic_delegation.coil >"$tmp/generic_leaf.coil"
echo 'fn count() -> int { return released; }' >>"$tmp/generic_leaf.coil"
{
    echo 'use generic_leaf::{numbers, texts, count};'
    sed -n '/^use /p' scripts/trace_generic_delegation.coil
    sed -n '/^fn main()/,$p' scripts/trace_generic_delegation.coil | sed 's/, released/, count()/'
} >"$tmp/import_generic.coil"
args[0]="$tmp/import_generic.coil"
for opt in -O0 -O2; do
    generic_check "$coil" --mir "$opt" "${args[@]}"
    "$coil" compile "$opt" "${args[@]}" -o "$tmp/import_generic.ccoil"
    generic_check "$coil" run --mir --no-build-cache "$tmp/import_generic.ccoil"
done
echo "imported generic delegation traces the active instantiation"

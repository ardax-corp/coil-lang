#!/usr/bin/env bash
# Run with COIL RUNNER_WASM STDLIB_ROOT. The weak observation precedes
# shutdown. Neither a deferred drop nor a shutdown-only error can pass.
set -euo pipefail
fixture=$(dirname "$0")/wasm_sync_drop.coil
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cp "$(dirname "$0")/wasm_conditional_drop.coil" "$tmp/conditional.coil"
cp "$fixture" "$tmp/ordered.coil"
cp "$(dirname "$0")/wasm_pair_drop.coil" "$tmp/pair.coil"
cp "$(dirname "$0")/wasm_field_drop.coil" "$tmp/field.coil"
sed -e '/^use gc/i use task::sleep;' -e 's/double(); score/sleep(1); double(); score/' "$fixture" > "$tmp/parking.coil"
# The first callback succeeds, the second overflows in its direct helper.
sed 's/static let score: int = 0;/static let score: int = 4611686018427387903;/' "$fixture" > "$tmp/overflow.coil"

# Both pair boxes must follow the tracing strategy, even after clear.
sed '/    let first: Vec<Ticket>/,/    if last\[0\].id/c\
    let links: Vec<(Ticket, Waiter)> = [];\
    links.push((a, new Waiter(19)));\
    links.push((a, new Waiter(17)));\
    links.clear();\
    if links.len() != 0 { panic "clear"; }' "$fixture" > "$tmp/clear.coil"

# Weak handles remain counted. Clearing this temporary vector leaves
# a genuine pending release in compiled code, independently of whether
# tuple boxes are traced. The sweep must not drain it under a batch hold.
sed '/    if last\[0\].id/i\
    let transient: Vec<Weak<Ticket>> = [];\
    transient.push(weak(a));\
    transient.clear();' "$fixture" > "$tmp/pending.coil"

# Reporting between requests lets normal code drain the pending handle.
# A fresh snapshot can then authorize the remaining callbacks.
awk '/^    collect\(\);/ {
    print
    print "    let _ = println(format(\"%i %i\", tickets, waiters));"
    if (++n == 2) print
    next
} { print }' "$tmp/pending.coil" > "$tmp/recovery.coil"

for mode in 0 1; do
  for level in 0 2; do
    for case in conditional field pair ordered parking overflow clear pending recovery; do
      out="$tmp/$case-$level-$mode"
      COIL_WASM_CODEGEN=$mode "$1" package --root "$3" --target wasm32-wasip1 --runner "$2" \
        --memory gc --auto-par off --fold-calls off --no-build-cache -O"$level" \
        -o "$out.wasm" "$tmp/$case.coil" 2>"$out.pack" || { cat "$out.pack"; exit 1; }
      if [[ $mode == 1 ]]; then
        grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.pack"
      fi
      status=0
      COIL_ROOT_PARITY=report node --no-warnings --no-turbo-fast-api-calls "$(dirname "$0")/wasi_coil.mjs" \
        "$out.wasm" >"$out.got" 2>"$out.log" || status=$?
      grep -q 'parity=ok' "$out.log"
      case "$case" in
        conditional)
          [[ $status == 0 && $(grep -c 'parity=ok' "$out.log") == 129 ]]
          ! grep -q 'callback-risk retain-all' "$out.log" || exit 1
          printf '3968 128 63488\n' | diff -u - "$out.got" ;;
        field)
          [[ $status == 0 && $(grep -c 'parity=ok' "$out.log") == 513 ]]
          ! grep -q 'callback-risk retain-all' "$out.log" || exit 1
          # Check every returned scope and the sum of both aliased receivers'
          # fields. Compare managed bytes before any output can drain work.
          awk 'NR==1 { if ($0 != "512 512 140544 512") exit 1 }
               NR==2 { if (NF != 2 || $1 < 0 || $2 != $1) exit 1 }
               END { if (NR != 2) exit 1 }' "$out.got" ;;
        pair)
          [[ $status == 0 && $(grep -c 'parity=ok' "$out.log") == 3 ]]
          ! grep -q 'callback-risk retain-all' "$out.log" || exit 1
          printf '1 2 5 0 0\n1 2 5 0 0\n' | diff -u - "$out.got" ;;
        ordered)
          [[ $status == 0 ]]
          printf '1 1 2 0\n' | diff -u - "$out.got" ;;
        parking)
          [[ $status == 0 && $(grep -c 'callback-risk retain-all' "$out.log") == 2 ]]
          printf '0 0 0 37\n' | diff -u - "$out.got" ;;
        clear)
          [[ $status == 0 && $(grep -c 'parity=ok' "$out.log") == 2 ]]
          printf '1 2 5 0\n' | diff -u - "$out.got" ;;
        pending)
          [[ $status == 0 ]]
          if [[ $mode == 1 ]]; then
            [[ $(grep -c 'callback-risk retain-all' "$out.log") == 2 ]]
            printf '0 0 0 37\n' | diff -u - "$out.got"
          else
            # The interpreter has already released the handle.
            printf '1 1 2 0\n' | diff -u - "$out.got"
          fi ;;
        recovery)
          [[ $status == 0 && $(grep -c 'parity=ok' "$out.log") == 3 ]]
          if [[ $mode == 1 ]]; then
            [[ $(grep -c 'callback-risk retain-all' "$out.log") == 1 ]]
            printf '0 0\n1 1\n1 1 2 0\n' | diff -u - "$out.got"
          else
            printf '1 1\n1 1\n1 1 2 0\n' | diff -u - "$out.got"
          fi ;;
        overflow)
          [[ $status == 1 && ! -s $out.got ]]
          grep -q 'panic: integer overflow' "$out.log"
          grep -q 'in Ticket::drop' "$out.log" ;;
      esac
      echo "ok $case O$level codegen=$mode"
    done
  done
done

#!/usr/bin/env bash
# A live resource must not prevent an unrelated explicit trace.
set -euo pipefail
coil=$(realpath "$1")
runner=$(realpath "$2")
stdlib=$(realpath "$3")
root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
cat > live.coil <<'COIL'
use gc::{Weak, weak, upgrade, collect};
use io::sync::println;

shared class Ticket { pub id: int, }
shared class Item { pub id: int, }
static let held: Vec<Ticket> = [];
static let drops: int = 0;
impl Ticket {
    fn drop() {
        drops += 1;
        let _ = println("drop");
    }
}
#[inline(never)]
fn make() -> Weak<Item> {
    let items = [new Item(42)];
    return weak(items[0]);
}
fn main() {
    held.push(new Ticket(37));
    let w = make();
    collect();
    collect();
    if held[0].id != 37 || drops != 0 { panic "lost live resource"; }
    match upgrade(w) {
        Some(_) => { let _ = println("retained"); },
        None => { let _ = println("cleared"); },
    }
}
COIL
for codegen in 0 1; do
    for level in 0 2; do
        COIL_WASM_CODEGEN=$codegen "$coil" package --target wasm32-wasip1 --runner "$runner" \
            --memory gc --root "$stdlib" -O"$level" --no-build-cache live.coil -o live.wasm 2>build.log || {
            cat build.log >&2
            exit 1
        }
        if [[ $codegen == 1 ]]; then
            grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' build.log
        fi
        COIL_ROOT_PARITY=report node --no-warnings --no-turbo-fast-api-calls "$root/scripts/wasi_coil.mjs" live.wasm >out 2>log
        printf 'cleared\ndrop\n' | diff -u - out
        [[ $(grep -c 'gc complete .*parity=ok' log) == 2 ]]
        echo "ok codegen=$codegen -O$level"
    done
done

# Watch Coil reuse memory

Tested on Linux x86_64 with Rust 1.100.1, a C linker, Git and Bash.
From an empty directory with access to both repositories, run

```bash
git clone https://github.com/ardax-corp/coil-stdlib.git
git -C coil-stdlib checkout --detach 5fd11a3c43116a521287c09b53bff6d82c05d368
git clone --branch codex/3383-memory-hooks https://github.com/ardax-corp/coil-lang.git
cd coil-lang
git checkout --detach 78fc6b5be2ec795e926684352b36fca02fac8733
git restore --source origin/codex/3383-memory-hooks -- examples/memory-demo
cargo build --locked --release -p coil
bash examples/memory-demo/check.sh
```

The script checks stdout and exits nonzero on a mismatch. It runs both
custom strategies twice, first on native x64 and then with `--mir`.
To try just the built-ins with the staging compiler from #3326, keep the
same demo files and run from the same directory

```bash
git worktree add --detach ../coil-stage 8e5d4fdcb879f9aae908d078c767f4972cc55128
cargo build --locked --release -p coil --manifest-path ../coil-stage/Cargo.toml
COIL=../coil-stage/target/release/coil bash examples/memory-demo/check.sh --builtin-only
```

## Run one at a time

```bash
bin=target/release/coil
for mode in rc arena; do
    "$bin" --root ../coil-stdlib/src --fold-calls off --memory "$mode" examples/memory-demo/builtin.coil
done
for mode in bump recycle; do
    "$bin" --root ../coil-stdlib/src --fold-calls off --memory "$mode" --allow-memory examples/memory-demo/custom.coil
done
```

Expected output in order, omitting the check script's headings

```text
sum 8128
heap bytes reclaimed
sum 8128
heap bytes still charged
sum 16129
released slots available
second list advanced cursor
sum 16129
released slots available
second list reused slots
```

The first program builds and sums a 128-node list. It compares
`gc::heap_bytes()` before and after the call, before printing. Counting
releases the nodes as owners disappear. Arena retains the charge until
heap teardown. This measures managed bytes, not process RSS.

The second program builds 128 nodes, then 127. Both classes implement
Counting ownership and link released slots onto their size class's free
list. Bump always advances the cursor. Recycle takes a free slot first.
The program reads the cursor around the second list, so the result comes
from the heap itself. The workload fits one chunk. Only grant
`--allow-memory` to code you trust. These methods use raw heap layouts.

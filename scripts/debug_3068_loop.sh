#!/usr/bin/env bash
# Temporary (#3068): run packaged JIT apps many times, four loops at once;
# on a run that takes over 20 s, dump every thread's stack with gdb.
set -u
mkdir -p hang-dumps pk
coil=./target/debug/coil.exe
embed=./target/debug/coil-embed.exe
root=.deps/coil-stdlib/src
cat > pk/panic.coil <<'C'
fn inner(int x) -> int {
    if x > 2 {
        panic("boom: x too large");
    }
    return x;
}

fn main() {
    let v: Vec<int> = [1, 2, 3];
    let i = inner(v[2]);
}
C
$coil package --root $root examples/fib.coil -o pk/fib.exe --runner $embed || exit 1
$coil package -O 0 pk/panic.coil -o pk/panic.exe --runner $embed || exit 1
pk/fib.exe; echo "fib rc=$?"
COIL_BACKTRACE=1 pk/panic.exe; echo "panic rc=$?"
loop() {
  local app=$1 n=$2 tag=$3 hung=0
  for i in $(seq 1 "$n"); do
    COIL_BACKTRACE=1 "$app" > /dev/null 2>&1 &
    local pid=$! t=0
    while kill -0 "$pid" 2>/dev/null; do
      sleep 0.05; t=$((t + 1))
      if [ "$t" -ge 400 ]; then
        hung=$((hung + 1))
        local win
        win=$(cat /proc/$pid/winpid)
        echo "HANG $app run $i (winpid $win)"
        gdb -p "$win" -batch -ex "info threads" -ex "thread apply all bt 40" > "hang-dumps/$tag-$i.txt" 2>&1
        head -c 20000 "hang-dumps/$tag-$i.txt"
        kill -9 "$pid"; taskkill //F //PID "$win" > /dev/null 2>&1
        break
      fi
    done
    wait "$pid" 2>/dev/null
  done
  echo "$tag: $hung hung of $n"
}
start=$(date +%s)
loop pk/fib.exe 600 fib-a & loop pk/panic.exe 600 panic-a & loop pk/fib.exe 600 fib-b & loop pk/panic.exe 600 panic-b &
wait
echo "done in $(( $(date +%s) - start ))s"
ls hang-dumps

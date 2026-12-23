#!/bin/sh
# Run what was packaged for x86_64-linux-android on a running emulator
# (`adb` on PATH): the hello world executable linked with the NDK's clang,
# and the host that opens the `--emit shared` library. Compares what each
# prints.
#
#   scripts/android/emulator_check.sh DIR
#
# DIR holds hello, host and libgame.so (cross.yml's android job).
set -eu

dir="$1"
dev=/data/local/tmp/coil
adb wait-for-device
adb shell "rm -rf $dev && mkdir -p $dev"
adb push "$dir/hello" "$dir/host" "$dir/libgame.so" "$dev/"
adb shell "chmod 755 $dev/hello $dev/host"
adb shell getprop ro.build.version.sdk

check() {
  want="$1"
  shift
  got="$(adb shell "$@" | tr -d '\r')"
  echo "$got"
  if [ "$got" != "$want" ]; then
    echo "error: \`$*\` printed the above; expected:" >&2
    echo "$want" >&2
    adb logcat -d | tail -50 >&2 || true
    exit 1
  fi
}

check "hello from coil: fib(20)=6765 words=2 f=7.25" "cd $dev && ./hello"
check "total 6
hello, android
fib 6765
said from coil
hidden 1" "cd $dev && ./host ./libgame.so"
echo "android: ok"

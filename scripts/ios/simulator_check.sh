#!/bin/sh
# Package scripts/android/game.coil for iOS, as Xcode takes it, and run it in
# the iOS simulator: a static library for the device and one for the
# simulator, packed as an .xcframework, and a C host (scripts/ios/host.c)
# linked with the simulator's library by the SDK's clang, as an app's
# link does. Runs on macOS with Xcode.
#
#   scripts/ios/simulator_check.sh COIL STDLIB_SRC OUT
set -eu

coil="$1"
stdlib="$2"
out="$3"
min=14.0
rm -rf "$out"
mkdir -p "$out/ios" "$out/sim"

"$coil" package --target aarch64-apple-ios --emit lib --root "$stdlib" scripts/android/game.coil -o "$out/ios/libgame.a"
"$coil" package --target aarch64-apple-ios-sim --emit lib --root "$stdlib" scripts/android/game.coil -o "$out/sim/libgame.a"
for p in ios sim; do
  mkdir -p "$out/$p/include"
  mv "$out/$p/game.h" "$out/$p/include/"
done
xcodebuild -create-xcframework \
  -library "$out/ios/libgame.a" -headers "$out/ios/include" \
  -library "$out/sim/libgame.a" -headers "$out/sim/include" \
  -output "$out/Game.xcframework"
ls "$out/Game.xcframework"

xcrun -sdk iphonesimulator clang -target "arm64-apple-ios$min-simulator" \
  -I "$out/sim/include" scripts/ios/host.c "$out/sim/libgame.a" -o "$out/host"
# The device library links too (not run: no device here).
xcrun -sdk iphoneos clang -target "arm64-apple-ios$min" \
  -I "$out/ios/include" scripts/ios/host.c "$out/ios/libgame.a" -o "$out/host-device"
xcrun vtool -show-build "$out/host" | grep -i -A3 platform || true

udid="$(xcrun simctl list devices available -j | python3 -c '
import json, sys
devices = json.load(sys.stdin)["devices"]
for runtime, list_ in sorted(devices.items(), reverse=True):
    if "iOS" in runtime:
        for d in list_:
            if d["name"].startswith("iPhone"):
                print(d["udid"]); sys.exit(0)
sys.exit("no iPhone simulator")
')"
xcrun simctl boot "$udid" 2>/dev/null || true
xcrun simctl bootstatus "$udid" -b

want="total 6
hello, ios
fib 6765
said from coil"
got="$(xcrun simctl spawn "$udid" "$PWD/$out/host" | tr -d '\r')"
echo "$got"
xcrun simctl shutdown "$udid" || true
if [ "$got" != "$want" ]; then
  echo "error: the host printed the above; expected:" >&2
  echo "$want" >&2
  exit 1
fi
echo "ios: ok"

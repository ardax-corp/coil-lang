# iOS

`coil package --target aarch64-apple-ios` (devices) and
`--target aarch64-apple-ios-sim` (the simulator on Apple silicon) build a
static library an iOS app links in Xcode (#3514):

```
coil package --target aarch64-apple-ios --emit lib game.coil -o ios/libgame.a
coil package --target aarch64-apple-ios-sim --emit lib game.coil -o sim/libgame.a
xcodebuild -create-xcframework \
  -library ios/libgame.a -headers ios/include \
  -library sim/libgame.a -headers sim/include \
  -output Game.xcframework
```

Each writes `game.h` beside the library: the embedding API
(`coil_runtime_new` first) and a prototype per `extern fn`
([embedding.md](embedding.md)). Move it into the headers directory the
`.xcframework` takes. The app calls `coil_runtime_new()` once, then the
`extern fn`s.

## What it is

- AOT code on the runtime written in Coil (`compiler/src/prelude/rt.coil`,
  `target::os()` is `"ios"`, which takes macOS's Darwin branches). Nothing
  else links in: the library needs only libSystem, which every app has.
- Mach-O for arm64 with Apple's calling convention. Each object's build
  version names its platform (iOS, or the iOS simulator) and the oldest iOS
  it runs on, 14.0 (`IOS_MIN` in `coil-native`), which Xcode's linker
  checks against the app's deployment target.
- Armv8.0 code, as for Linux on AArch64: no LSE, FP16 or dot product, which
  macOS turns on, since iOS 14 runs on chips without them.
- Any host builds it, with no kit: the final link and the signing are
  Xcode's. On a Mac the library is made with `ar`; elsewhere with
  `llvm-ar` (beside lld, on `PATH`, or `AR`).

## Refused

- An executable, `--emit shared`: an app is linked and signed in Xcode.
- `--no-aot` and `--runner`: an iOS app may not make executable memory, so
  the JIT cannot run there.
- `--runtime rust`: the Rust runtime is not built for iOS.

Running a child process fails at run time with the system's error: an iOS
app may not start one.

## Tests

- `tests/cross_target_cli.rs`: objects for both triples, their platform
  and minimum iOS in the build version, and what is refused.
- CI's `cross` workflow (`cross.yml`, job `ios`, on the macOS runner): both
  libraries packed as an `.xcframework`, a C host
  (`scripts/ios/host.c`) linked with each by the SDK's clang, and run in the
  iOS simulator (`scripts/ios/simulator_check.sh`).

tvOS (`aarch64-apple-tvos`) should follow the same way: a row in
`src/target.rs` and its `PLATFORM_TVOS` build version.

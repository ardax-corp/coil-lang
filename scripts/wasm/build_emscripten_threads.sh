#!/usr/bin/env bash
# Build the Emscripten runner with threads (#3519, `coil package --threads`;
# docs/internals/wasm.md, "Threads"): coil-embed with atomics and shared
# memory, linked with `-pthread`, so `thread::spawn` jobs and auto-par run on
# web workers.
#
#   scripts/wasm/build_emscripten_threads.sh [OUT_DIR]
#
# Rust's prebuilt standard library for wasm32-unknown-emscripten has no
# atomics, so it is built again with them (`-Zbuild-std`), which needs a
# nightly toolchain with rust-src: COIL_THREADS_NIGHTLY (default below), which
# this script installs. emcc must be on PATH. Writes coil-embed-threads.wasm
# and coil-embed-threads.js, the names they have in the Emscripten kit, to
# OUT_DIR (default target/emthreads).
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
out=${1:-$root/target/emthreads}
nightly=${COIL_THREADS_NIGHTLY:-nightly-2026-12-26}

rustup toolchain install "$nightly" --profile minimal -c rust-src -t wasm32-unknown-emscripten >/dev/null
cd "$root"
RUSTFLAGS="-Zunstable-target-features -C target-feature=+atomics,+bulk-memory,+mutable-globals" \
  cargo "+$nightly" build -Zbuild-std=std,panic_abort --release \
  --target wasm32-unknown-emscripten --target-dir target/emthreads -p coil-embed
built=target/emthreads/wasm32-unknown-emscripten/release
mkdir -p "$out"
cp "$built/coil_embed.wasm" "$out/coil-embed-threads.wasm"
cp "$built/coil-embed.js" "$out/coil-embed-threads.js"
echo "wrote $out/coil-embed-threads.wasm and coil-embed-threads.js"

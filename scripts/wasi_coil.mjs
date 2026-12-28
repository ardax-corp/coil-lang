#!/usr/bin/env node
// Run a wasm32-wasip1 build of `coil` under Node's WASI, like the native
// binary: `node scripts/wasi_coil.mjs path/to/coil.wasm [coil args…]`.
//
// The current directory is preopened as `.` (relative paths work as with a
// cwd) and the system temp directory as `/tmp`. Paths outside those two are
// not reachable, so pass roots and files relative to the current directory.
// With `WASI_ROOT=1` the current directory is `/` instead and nothing else is
// there, as in a page.
//
// Run Node with `--no-turbo-fast-api-calls`: Node 22 can collect garbage
// inside a WASI fast API call (path_open) and segfault walking the frames.
import { readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { WASI } from "node:wasi";

const [wasm, ...args] = process.argv.slice(2);
if (!wasm) {
  console.error("usage: wasi_coil.mjs COIL_WASM [args…]");
  process.exit(2);
}
const wasi = new WASI({
  version: "preview1",
  args: ["coil", ...args],
  // No HOME or XDG_CACHE_HOME: the host's home is not preopened, and caches
  // under it would land in the current directory instead.
  env: Object.fromEntries(Object.entries(process.env).filter(([k]) => k !== "HOME" && k !== "XDG_CACHE_HOME")),
  preopens: process.env.WASI_ROOT === "1" ? { "/": process.cwd() } : { ".": process.cwd(), "/tmp": tmpdir() },
  returnOnExit: true,
});
const module = await WebAssembly.compile(readFileSync(wasm));
const imports = wasi.getImportObject();
// A pointer past 2 GiB comes as a negative number, which Node's WASI refuses.
for (const [name, call] of Object.entries(imports.wasi_snapshot_preview1)) {
  imports.wasi_snapshot_preview1[name] = (...args) => call(...args.map((a) => (typeof a === "number" ? a >>> 0 : a)));
}
const instance = await WebAssembly.instantiate(module, imports);
process.exitCode = wasi.start(instance);

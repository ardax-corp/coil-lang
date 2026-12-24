// Drive a packaged program's frames as a page's requestAnimationFrame would
// (scripts/wasm/frames.coil, #3516): `coil_wasm_drive_frames` before
// `_start`, then `coil_wasm_frame` once per frame until it returns 0 (main
// returned) or -1 (main panicked).
//
//   node scripts/wasm/frames_host.mjs app.wasm
import { readFile } from "node:fs/promises";
import { WASI } from "node:wasi";

const wasi = new WASI({ version: "preview1", args: ["app.wasm"], env: {}, returnOnExit: true });
const module = await WebAssembly.compile(await readFile(process.argv[2]));
const instance = await WebAssembly.instantiate(module, wasi.getImportObject());
const x = instance.exports;
x.coil_wasm_drive_frames();
wasi.start(instance);
console.log("page: started");
let frame = 0;
let state = 1;
while (state === 1 && frame < 100) {
  frame++;
  state = x.coil_wasm_frame();
  console.log(`page: frame ${frame} -> ${state} (turns ${x.turns_so_far()})`);
}

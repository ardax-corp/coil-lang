// Instantiate a packaged program with exported `extern fn`s
// (scripts/wasm/exports.coil), run its `main`, then call the exports as a
// page would, after startup:
//
//   node scripts/wasm/exports_host.mjs app.wasm
import { readFile } from "node:fs/promises";
import { WASI } from "node:wasi";

const wasi = new WASI({ version: "preview1", args: ["app.wasm"], env: {} });
const module = await WebAssembly.compile(await readFile(process.argv[2]));
const instance = await WebAssembly.instantiate(module, wasi.getImportObject());
const x = instance.exports;
wasi.start(instance);

const enc = new TextEncoder();
const dec = new TextDecoder();
// A C string in the module's memory, from `coil_wasm_alloc`.
function cString(text) {
  const bytes = enc.encode(text);
  const p = x.coil_wasm_alloc(bytes.length + 1);
  const m = new Uint8Array(x.memory.buffer, p, bytes.length + 1);
  m.set(bytes);
  m[bytes.length] = 0;
  return [p, bytes.length + 1];
}
function readCString(p) {
  const m = new Uint8Array(x.memory.buffer);
  let end = p;
  while (m[end] !== 0) end++;
  return dec.decode(m.subarray(p, end));
}

let t = 0n;
for (let f = 0n; f < 4n; f++) t = x.frame(f);
console.log(`total ${t}`);
console.log(`scale ${x.scale(1.25, 1)} ${x.scale(1.25, 0)}`);
const [name, n] = cString("page");
console.log(readCString(x.greet(name)));
x.coil_wasm_free(name, n);
const [text, m] = cString("said from coil");
x.say(text);
x.coil_wasm_free(text, m);

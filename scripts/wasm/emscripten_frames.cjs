// Drive a program packaged for wasm32-unknown-emscripten as its page does
// (src/package_wasm.rs `page`): `coil_wasm_drive_frames` before main, then
// `coil_wasm_frame` once per frame until it returns 0 (main returned) or -1
// (main panicked). Node has no requestAnimationFrame: setImmediate stands in.
//
//   node scripts/wasm/emscripten_frames.cjs app.js
const fs = require("node:fs");
const path = require("node:path");

const Module = {
  preRun: [() => Module._coil_wasm_drive_frames()],
  postRun: [
    () => {
      console.log("page: started");
      let frame = 0;
      const step = () => {
        frame++;
        const state = Module._coil_wasm_frame();
        console.log(`page: frame ${frame} -> ${state} (turns ${Module._turns_so_far()})`);
        if (state === 1 && frame < 100) setImmediate(step);
      };
      setImmediate(step);
    },
  ],
};
// The script reads a `Module` it finds in scope, as a page's global one.
const script = path.resolve(process.argv[2]);
const run = new Function("Module", "require", "__dirname", "__filename", fs.readFileSync(script, "utf8"));
run(Module, require, path.dirname(script), script);

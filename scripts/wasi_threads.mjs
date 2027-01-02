#!/usr/bin/env node
// Runs a module of `wasm32-wasip1-threads` under Node's WASI:
// `node scripts/wasi_threads.mjs path/to/program.wasm [args…]`. Each thread is an instance in a
// worker of its own, the first one too, so that this thread hears of the end at once. The
// directories are those of `wasi_coil.mjs`, and so are the flags Node needs.
import { readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { WASI } from "node:wasi";
import { BroadcastChannel, Worker, isMainThread, workerData } from "node:worker_threads";

const own = new URL(import.meta.url);

// The size the memory begins with, which the module says: the number after the import
// `env.memory` and the byte for "shared with a limit".
function pagesOf(bytes) {
  const mark = Buffer.from("\x03env\x06memory\x02\x03", "latin1");
  let at = bytes.indexOf(mark) + mark.length;
  if (at < mark.length) {
    return 0;
  }
  let pages = 0;
  for (let shift = 0; ; shift += 7) {
    const b = bytes[at++];
    pages |= (b & 127) << shift;
    if (b < 128) {
      return pages;
    }
  }
}

function start(data) {
  new Worker(own, { workerData: data, argv: process.argv.slice(2), stdout: false, stderr: false });
}

if (isMainThread) {
  const [wasm] = process.argv.slice(2);
  if (!wasm) {
    console.error("usage: wasi_threads.mjs PROGRAM_WASM [args…]");
    process.exit(2);
  }
  const bytes = readFileSync(wasm);
  const module = new WebAssembly.Module(bytes);
  const memory = new WebAssembly.Memory({ initial: pagesOf(bytes), maximum: 65536, shared: true });
  const channel = `coil-${process.pid}`;
  const ends = new BroadcastChannel(channel);
  ends.onmessage = ({ data }) => {
    if (data.why) {
      console.error(data.why);
    }
    process.exit(data.status);
  };
  start({ module, memory, channel, ids: new Int32Array(new SharedArrayBuffer(4)), id: 0, block: 0 });
} else {
  const { module, memory, channel, ids, id, block } = workerData;
  const ends = new BroadcastChannel(channel);
  const over = new Error("over");
  const end = (status, why) => {
    ends.postMessage({ status, why });
    throw over;
  };
  const wasi = new WASI({
    version: "preview1",
    args: ["coil", ...process.argv.slice(3)],
    env: Object.fromEntries(Object.entries(process.env).filter(([k]) => k !== "HOME" && k !== "XDG_CACHE_HOME")),
    preopens: { ".": process.cwd(), "/tmp": tmpdir() },
    returnOnExit: false,
  });
  const calls = {};
  for (const [name, call] of Object.entries(wasi.wasiImport)) {
    calls[name] = (...args) => call(...args.map((a) => (typeof a === "number" ? a >>> 0 : a)));
  }
  calls.proc_exit = (status) => end(status);
  const instance = new WebAssembly.Instance(module, {
    wasi_snapshot_preview1: calls,
    wasi: {
      "thread-spawn"(to) {
        const next = Atomics.add(ids, 0, 1) + 1;
        start({ module, memory, channel, ids, id: next, block: to });
        return next;
      },
    },
    env: { memory },
  });
  // Only the memory matters to it: what runs is called below.
  wasi.initialize({ exports: { memory } });
  try {
    if (id === 0) {
      instance.exports._start();
      end(0);
    } else {
      instance.exports.wasi_thread_start(id, block);
      ends.close();
    }
  } catch (e) {
    if (e !== over) {
      ends.postMessage({ status: 134, why: e.stack });
    }
  }
}

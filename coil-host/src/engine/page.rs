//! A program's module run by the page `coil` itself runs in (the website
//! playground): the page's engine compiles it to machine code.
//!
//! The page provides the file [`RUN`]. Each opening of it is one run. `coil`
//! writes, with every number a little-endian `u32`:
//!
//! - `1` when what the program prints comes back in the reply, else `0`;
//! - the number of arguments, and of each its length and its UTF-8 bytes;
//! - an address and the word to write there before the start (address 0:
//!   none);
//! - the address and the length of the memory to send back;
//! - the module.
//!
//! It then reads how the run ended: `0` and the exit status, `1` and `0` when
//! the program trapped, or `2` and `0` when the module did not load, and the
//! engine in `coil` runs it. Three blocks follow, each a length and its bytes:
//! the standard output, the standard error (after a trap also what it was)
//! and the memory asked for.
use std::io::{Read, Write};

use coil_wasm::coil_rt::Test;

use super::{Ended, Printed};

const RUN: &str = "/.coil-wasm-run";

/// Whether the page runs programs.
pub fn there() -> bool {
    std::path::Path::new(RUN).exists()
}

/// One run, or `None` when the page has no way to do it.
pub fn run(module: &[u8], test: &Test, case: Option<usize>, args: &[String], output: Option<&(Printed, Printed)>) -> Result<Option<Ended>, String> {
    if module.is_empty() {
        return Ok(None);
    }
    let Ok(mut page) = std::fs::OpenOptions::new().read(true).write(true).open(RUN) else { return Ok(None) };
    let start = match case {
        Some(case) => [test.start, *test.starts.get(&case).ok_or_else(|| format!("the module has no test case {case}"))?],
        None => [0, 0],
    };
    let mut head = Vec::new();
    let mut word = |n: u32, bytes: &[u8]| {
        head.extend_from_slice(&n.to_le_bytes());
        head.extend_from_slice(bytes);
    };
    word(u32::from(output.is_some()), &[]);
    word(args.len() as u32, &[]);
    for arg in args {
        word(arg.len() as u32, arg.as_bytes());
    }
    for n in [start[0], start[1], test.probes, 4 * test.probes_len as u32] {
        word(n, &[]);
    }
    let mut reply = Vec::new();
    page.write_all(&head).and_then(|()| page.write_all(module)).and_then(|()| page.read_to_end(&mut reply)).map_err(|e| format!("the page did not run it: {e}"))?;
    let mut at = &reply[..];
    let mut take = |n: usize| at.split_off(..n).ok_or_else(|| "the page did not say how the run ended".to_string());
    let mut words = [0u32; 2];
    for w in &mut words {
        *w = u32::from_le_bytes(take(4)?.try_into().map_err(|_| "no word")?);
    }
    let mut blocks = [&[][..]; 3];
    for b in &mut blocks {
        let n = u32::from_le_bytes(take(4)?.try_into().map_err(|_| "no word")?);
        *b = take(n as usize)?;
    }
    if words[0] > 1 {
        return Ok(None);
    }
    if let Some((stdout, stderr)) = output {
        for (to, what) in [(stdout, blocks[0]), (stderr, blocks[1])] {
            to.clone().write_all(what).map_err(|e| e.to_string())?;
        }
    }
    let trapped = words[0] == 1;
    Ok(Some(Ended {
        status: if trapped { 1 } else { words[1] as i32 },
        timed_out: false,
        fault: trapped.then(|| "WebAssembly trap".to_string()),
        hits: blocks[2].as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect(),
    }))
}

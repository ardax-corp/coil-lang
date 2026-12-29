//! The MIR section of an archive, for the `mir` package in Coil
//! (`self-hosted/mir`), which reads and writes it too.
//!
//! - `mir_section read OUT_DIR < LIST`: for the n-th `.ccoil` of the list,
//!   writes its section to `OUT_DIR/<n>.cnmir` and to `OUT_DIR/<n>.txt` each
//!   body's text and what the verifier says of it, and to `OUT_DIR/<n>.strings`
//!   the number of string literals.
//! - `mir_section hosts`: the names of the runtime's functions, by number.
//! - `mir_section pack ARCHIVE SECTION OUT [STRINGS]`: `ARCHIVE` with its section
//!   replaced and the literals of `STRINGS` after its own, each written as its
//!   length in bytes, a new line and the bytes.

use compiler::native_mir::archive;
use std::fmt::Write as _;
use std::io::BufRead;

fn load(path: &str) -> common::ArchivedProgram {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    common::decode_archived_program(&bytes).unwrap_or_else(|e| panic!("{path}: {e:?}"))
}

fn text(section: &[u8]) -> Result<String, String> {
    let (bodies, _) = archive::decode(section)?;
    let mut out = String::new();
    for b in bodies {
        let mut f = Some(&b.mir);
        while let Some(m) = f {
            writeln!(out, "{m}").unwrap();
            writeln!(out, "{}", m.verify().and_then(|()| m.verify_dominance()).map_or_else(|why| format!("refused: {why}"), |()| "ok".into())).unwrap();
            f = m.cleanup.as_deref();
        }
    }
    Ok(out)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["read", dir] => {
            for (n, path) in std::io::stdin().lock().lines().enumerate() {
                let program = load(&path.expect("a path"));
                let text = text(&program.native_mir).unwrap_or_else(|e| panic!("{e}"));
                std::fs::write(format!("{dir}/{n}.cnmir"), &program.native_mir).expect("write the section");
                std::fs::write(format!("{dir}/{n}.txt"), text).expect("write the text");
                std::fs::write(format!("{dir}/{n}.strings"), program.strings.len().to_string()).expect("write the count");
            }
        }
        ["hosts"] => {
            for n in common::HOST_NATIVES {
                println!("{}", n.name);
            }
        }
        ["pack", archive, section, out, ref strings @ ..] if strings.len() < 2 => {
            let mut program = load(archive);
            if let [file] = strings {
                let text = std::fs::read_to_string(file).expect("the strings");
                let mut rest = text.as_str();
                while let Some((len, more)) = rest.split_once('\n') {
                    let (string, more) = more.split_at(len.parse().expect("a length"));
                    program.strings.push(string.into());
                    rest = more;
                }
            }
            program.native_mir = std::fs::read(section).expect("the section");
            archive::decode(&program.native_mir).unwrap_or_else(|e| panic!("{e}"));
            let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&program).expect("encode the archive");
            std::fs::write(out, bytes).expect("write the archive");
        }
        _ => panic!("usage: mir_section read OUT_DIR | hosts | pack ARCHIVE SECTION OUT [STRINGS]"),
    }
}

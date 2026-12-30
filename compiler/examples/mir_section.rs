//! The MIR section of an archive, for the `mir` package in Coil
//! (`self-hosted/mir`), which reads and writes it too.
//!
//! - `mir_section read OUT_DIR < LIST`: for the n-th `.ccoil` of the list,
//!   writes its section to `OUT_DIR/<n>.cnmir` and to `OUT_DIR/<n>.txt` each
//!   body's text and what the verifier says of it, and to `OUT_DIR/<n>.strings`
//!   the number of string literals and the highest number of a class.
//! - `mir_section header ARCHIVE`: what the archive has besides its MIR.
//! - `mir_section archive`: the version an archive has, and the names of the
//!   numbers of `mem::raw::layout`, for `link`.
//! - `mir_section hosts`: the names of the runtime's functions, by number.
//! - `mir_section effects`: what a call of each may do, as the bits of
//!   `opt::host`: 1 it only computes, 2 it may also run where it did not, 4 it
//!   is a leaf, 8 it only makes a new object.
//! - `mir_section pack ARCHIVE SECTION OUT [STRINGS TYPES]`: `ARCHIVE` with its section
//!   replaced and the literals of `STRINGS` after its own, each written as its
//!   length in bytes, a new line and the bytes, and its classes with those of
//!   `TYPES`, a line of word kinds for each.

use compiler::native_mir::archive;
use std::fmt::Write as _;
use std::io::BufRead;

fn load(path: &str) -> common::ArchivedProgram {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    common::decode_archived_program(&bytes).unwrap_or_else(|e| panic!("{path}: {e:?}"))
}

/// Without the records: their numbers are behind those of the classes.
fn last_type(program: &common::ArchivedProgram) -> u32 {
    program.class_word_kinds.iter().map(|c| c.type_id).filter(|t| *t < common::EARLY_DROP_FLAG).max().unwrap_or(0)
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
                std::fs::write(format!("{dir}/{n}.strings"), format!("{} {}", program.strings.len(), last_type(&program))).expect("write the count");
            }
        }
        ["header", archive] => {
            let bytes = std::fs::read(archive).expect("the archive");
            if let Err(e) = rkyv::access::<common::ArchivedArchivedProgram, rkyv::rancor::Error>(&bytes) {
                println!("{e}");
            }
            let p = load(archive);
            let again = rkyv::to_bytes::<rkyv::rancor::Error>(&p).expect("encode the archive");
            println!("as rkyv writes it: {}", again[..] == bytes[..]);
            println!("statics {} constants {} main {:?} memory {} {:?} {:?}", p.static_slot_count, p.constants.len(), p.main, p.memory, p.memory_options, p.strategy_type);
            println!("startup {:?}", p.startup);
            println!("static kinds {:?}", p.static_word_kinds);
            println!("classes {:?}", p.class_word_kinds);
            println!("hooks {:?} externs {:?} exports {:?} structs {:?}", p.strategy_hooks, p.externs, p.exports, p.struct_layouts);
            println!("files {:?} locs {} lines {} locals {}", p.source_files, p.debug_locs.len(), p.debug_lines.len(), p.fn_locals.len());
            println!("symbols {:?}", p.fn_symbols);
            println!("strings {:?}", p.strings);
        }
        ["archive"] => {
            println!("{}", common::ARCHIVE_VERSION);
            for n in common::memory_layout::NAMES {
                println!("{n}");
            }
        }
        ["hosts"] => {
            for n in common::HOST_NATIVES {
                println!("{}", n.name);
            }
        }
        ["effects"] => {
            for n in common::HOST_NATIVES {
                let (e, text) = (n.effects, common::EffectFlags::from_bits(common::EffectFlags::ALLOC));
                let bits = [e.is_pure(), e.is_pure() && !n.name.starts_with("packed_"), n.reach == common::HostReach::Leaf, e == text];
                println!("{}", bits.iter().enumerate().map(|(i, &b)| u32::from(b) << i).sum::<u32>());
            }
        }
        ["pack", archive, section, out, ref more @ ..] if matches!(more.len(), 0 | 2) => {
            let mut program = load(archive);
            if let [strings, types] = more {
                let text = std::fs::read_to_string(strings).expect("the strings");
                let mut rest = text.as_str();
                while let Some((len, more)) = rest.split_once('\n') {
                    let (string, more) = more.split_at(len.parse().expect("a length"));
                    program.strings.push(string.into());
                    rest = more;
                }
                let last = last_type(&program);
                let rows = std::fs::read_to_string(types).expect("the types");
                for (type_id, row) in (last + 1..).zip(rows.lines()) {
                    let kinds = row.split_whitespace().map(|k| k.parse().expect("a kind")).collect();
                    program.class_word_kinds.push(common::ClassWordKinds { type_id, kinds });
                }
            }
            program.native_mir = std::fs::read(section).expect("the section");
            archive::decode(&program.native_mir).unwrap_or_else(|e| panic!("{e}"));
            let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&program).expect("encode the archive");
            std::fs::write(out, bytes).expect("write the archive");
        }
        _ => panic!("usage: mir_section read OUT_DIR | header ARCHIVE | archive | hosts | effects | pack ARCHIVE SECTION OUT [STRINGS TYPES]"),
    }
}

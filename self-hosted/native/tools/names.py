#!/usr/bin/env python3
"""Write `src/native/names.coil`: the numbers and texts the runtime written in
Coil and the code that calls it agree on, as the Rust crate `common` has them.

    tools/names.py [--check]      from the folder of this package

`--check` only says whether the file is what it would write.
"""
import pathlib, subprocess, sys, tempfile, os

HERE = pathlib.Path(__file__).resolve().parents[1]
OUT = HERE / "src/native/names.coil"

RUST = r'''
use common::memory_layout as l;
use common::*;

fn text(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out + "\""
}

fn list(doc: &str, name: &str, items: impl IntoIterator<Item = String>) {
    println!("\n/// {doc}\nstatic let {name}: Vec<string> = [");
    for i in items {
        println!("    {},", text(&i));
    }
    println!("];");
}

fn pairs<'a>(doc: &str, name: &str, items: impl IntoIterator<Item = (&'a str, &'a str)>) {
    println!("\n/// {doc}\nstatic let {name}: Vec<(string, string)> = [");
    for (a, b) in items {
        println!("    ({}, {}),", text(a), text(b));
    }
    println!("];");
}

fn main() {
    println!("// Written by `tools/names.py` from the Rust crate `common`: do not edit.");
    println!("\n/// What `mem::raw::layout(k)` is in native code.\nstatic let LAYOUT_VALUES: Vec<int> = [");
    for k in 0..l::ENTRIES {
        println!("    {},", rt_layout::layout_value(k as i64));
    }
    println!("];");
    pairs("The functions native code calls by a C name, and the bodies they are.", "ENTRIES", RUNTIME_ENTRIES.iter().copied());
    pairs("Those that only a call back from C needs.", "CALLBACKS", RUNTIME_CALLBACK_ENTRIES.iter().copied());
    pairs("The functions that answer a family of host natives.", "FAMILIES", RUNTIME_HOST_FAMILIES.iter().map(|&(s, b, _)| (s, b)));
    pairs("A host native, and the C name of the family it is in.", "FAMILY_OF", RUNTIME_HOST_FAMILIES.iter().flat_map(|&(s, _, names)| names.iter().map(move |&n| (n, s))));
    pairs("The runtime's texts by name; a `MSG_` in its source is a place here.", "TEXTS", RUNTIME_TEXTS.iter().copied());
    list("The bodies `main` calls.", "MAIN_BODIES", RUNTIME_BODIES.iter().map(|s| s.to_string()));
    list("Those a program with threads needs too.", "THREAD_BODIES", RUNTIME_THREAD_BODIES.iter().map(|s| s.to_string()));
    list("Those the runtime itself names only by address.", "CODE_BODIES", RUNTIME_CODE_BODIES.iter().map(|s| s.to_string()));
    list("The C names of the memory strategy's functions.", "SLAB_SYMBOLS", SLAB_SYMBOLS.iter().map(|s| s.to_string()));
    list("The functions they are.", "SLAB_HOOKS", SLAB_HOOKS.iter().map(|s| s.to_string()));
    list("The host natives that may run code of the program, switch tasks, wait or collect.", "ENTERS",
        HOST_NATIVES.iter().enumerate().filter(|&(i, _)| host_enters_runtime(i as u64)).map(|(_, n)| n.name.to_string()));
    list("What a panic with each code says, empty where the code says it elsewhere.", "TRAPS",
        (0..=rt_layout::TRAP_BUDGET).map(|c| rt_layout::trap_message(c).unwrap_or("").to_string()));
}
'''


def made():
    root = HERE.parents[1]
    if not (root / "common/Cargo.toml").exists():
        root = pathlib.Path(os.environ["COIL_LANG"])
    with tempfile.TemporaryDirectory() as d:
        d = pathlib.Path(d)
        (d / "src").mkdir()
        (d / "src/main.rs").write_text(RUST)
        (d / "Cargo.toml").write_text(
            f'[package]\nname = "names"\nversion = "0.0.0"\nedition = "2024"\n[dependencies]\ncommon = {{ path = "{root}/common" }}\n[workspace]\n')
        (d / "Cargo.lock").write_text((root / "Cargo.lock").read_text())
        r = subprocess.run(["cargo", "run", "-q", "--offline"], cwd=d, capture_output=True, text=True,
                           env={**os.environ, "RUSTFLAGS": "-Awarnings"})
        if r.returncode:
            sys.exit(r.stderr[-4000:])
        return r.stdout


text = made()
if "--check" in sys.argv:
    if OUT.read_text() != text:
        sys.exit("src/native/names.coil is not what tools/names.py writes")
    print("the same")
else:
    OUT.write_text(text)

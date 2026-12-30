# mir

A program in MIR, the typed SSA form between Coil's compiler and its backends:
the data, the binary form in a `.ccoil`, the text of `coil dissect`, and the
checks. It depends on `coil-stdlib` alone and needs no grants.

```coil
use mir::read::read_section;
use mir::text::func_text;
use mir::verify::verify;

let section = read_section(bytes)?;
for body in section.bodies {
    verify(body.func)?;
    print(func_text(body.func))?;
}
```

| Module | Holds |
|--------|-------|
| `mir::inst` | types, instructions, terminators, and what each reads and defines |
| `mir::func` | `Section`, `Body`, `Func`, `Block` |
| `mir::read`, `mir::write` | the MIR section of an archive |
| `mir::text` | a function as text |
| `mir::verify` | structure, types and dominance |
| `mir::rename` | an instruction with other values in place of the ones it reads |
| `mir::reach` | names an object anew where it is taken for one of a class with more fields, for the native backend |
| `mir::host` | the names of the runtime's functions |

`docs/internals/pipeline.md` says what MIR means. The binary form is
`compiler/src/mir/archive.rs`, whose `FORMAT` must be `mir::read`'s: an archive
of another format is an error.

`verify` does not check the types of a runtime call's arguments, which the Rust
verifier does in debug builds.

`mir::host` is generated. After a change to `common/src/host.rs`, write the
names `target/release/examples/mir_section hosts` prints into it.

## Working on it

From this directory, with `coil-stdlib` beside `coil-lang`:

```sh
coil test tests --root src --root ../../../coil-stdlib/src
cargo build --release -p coil
cargo build --release -p compiler --example mir_section
python3 tools/compare.py --every 40   # seconds; without it, minutes
```

`compare.py` compiles the corpus with the Rust compiler and checks that this
package writes the bytes it read, prints the same text and takes and refuses
the same bodies.

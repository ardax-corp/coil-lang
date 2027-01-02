# opt

Makes the functions of a program in MIR faster. It takes a `mir::func::Section`
as the compiler lowered it, with the reference counts and what a panic must
release already in it, and changes its bodies in place. It depends on
`coil-stdlib` and `mir`, and needs no grants.

```coil
use mir::read::read_section;
use mir::write::write_section;
use opt::optimize::optimize;

let section = read_section(bytes)?;
optimize(section);
let bytes = write_section(section);
```

`optimize` keeps every function, for a section whose callers are elsewhere.
`optimize_program(section, roots, threads)` takes a whole program and the labels it
is entered at, drops the functions whose every call was copied, and may add twins of
others (`opt::words`, `opt::regions`). With `threads`, loops and calls that are worth
it run on several threads (`opt::forks`, `opt::arms`).

| Module | Does |
|--------|------|
| `opt::optimize` | runs the passes, the functions a body calls before it |
| `opt::settle` | tidies: blocks in order, joined where they can be, no unused values |
| `opt::values` | folds constants and tests, reuses what was computed or read before, drops bounds checks that cannot fail |
| `opt::thread` | goes past a test whose outcome the way to it decides |
| `opt::inline` | copies small functions to their calls |
| `opt::known` | calls a function value that can only be one function by its name |
| `opt::streams` | runs a generator in the function that makes and reads it, or in the generator that delegates to it (`yield from`) |
| `opt::apart` | keeps the words of an object or a small array that stays in its function as values, and drops objects that nothing reads |
| `opt::cuts` | reads a piece cut out of a string, one that is only read, in the string it was cut from |
| `opt::late` | makes an object that leaves its function on a few ways only on those |
| `opt::joins` | does the same for the objects of numbers that loops and branches choose from |
| `opt::words` | gives a function that returns, reads or writes numbers to a small object a twin that returns or takes its words, for calls that need no object; also where there is an object only in some cases |
| `opt::sums` | knows the values that are an object only in some cases, options, results and enums, and reads them from their words |
| `opt::regions` | makes objects that all go at one time in a region, which frees them at once |
| `opt::jobs` | says which functions and blocks only compute, and about what they cost |
| `opt::forks` | cuts a loop that adds up to numbers into parts for several threads |
| `opt::arms` | makes calls that do not need each other on several threads |
| `opt::meter` | runs a call with known arguments to know how much it does |
| `opt::pen` | writes the blocks that start and join jobs |
| `opt::alone` | drops the check that an object has one owner where it cannot have two, also where it is given away |
| `opt::passing` | drops the mark and the count of a name on the way to a part of an object, `a.b[i].c = v` |
| `opt::keeps` | tells which of its arguments a function may give another name, so that one owner stays one over a call |
| `opt::walks` | drops the counts and marks of a loop that goes through a tree or list the caller holds |
| `opt::counts` | drops counts of an object that another count keeps |
| `opt::early` | computes once in front of a test what both its ways compute |
| `opt::loops` | computes before a loop what is the same each time around, behind a copy of its test if it may stop the program |
| `opt::bulk` | makes one call of a loop that only pushes, or copies up to some element |
| `opt::scan` | finds the next byte a loop does something for, 64 at a time |
| `opt::lanes` | runs loops over arrays of numbers eight elements at a time |
| `opt::picks` | picks one of two numbers without a branch |
| `opt::homes` | drops stores to unwind homes that nothing can tell |
| `opt::merge` | gives homes that are not in use at the same time one place |
| `opt::shape`, `opt::turns` | dominators and loops, and loops whose index goes by one |
| `opt::effects`, `opt::host` | what an instruction or a function of the runtime may do |

A pass may count on a function being as `opt::settle` leaves it, and says so if
it leaves it otherwise.

## What has to stay as it is

- **Counts.** An object gets its owners from `rc.inc` and loses them with
  `rc.dec`. A pass that removes a use must not leave a count behind.
- **Homes.** Where a panic, a collection or a `drop` may run, each home holds
  an object the frame owns, or 0. `opt::homes` says which instructions those
  are.
- **Traps.** `int` arithmetic stops the program when it does not fit. It is
  not dropped, and not moved to where it did not run, unless another
  instruction stops for the same values.
- **Regions.** No object of a region is found once it is closed, and none is
  let go of over and over inside it: it would stay until the end. A home says
  while it is open, for the clean-up of a panic to close it.
- **Places.** A panic names the calls it came through. Inlined code keeps them
  in an `InlineScope`. The functions of a loop that may run on several threads
  (`__coil_par_*`) are found by their frames, so they and what calls them are
  not inlined.

## Work for other threads

A job only does ahead of time what the program would do anyway: code that only computes
(`opt::jobs`), so nobody can tell when it ran or that it did. The program joins it where
that code stood, and runs the code there if the job has nothing to give: no thread was
free, it panicked, or what it has cannot be added up. So what a program prints, how it
ends and the place of a panic are those of `--auto-par off`, also where the sum of a part
is in range and the whole is not. A job tells the least and the greatest number on its
way, from which the joining thread knows that no sum in between was out of range.

What is worth a job is known while compiling, but for what depends on the bounds of a
loop or on one number a call gets, which a test in front of it looks at. Left as they are:

- a loop that goes by other than one, or can be left early,
- one that adds up floats, whose sum depends on the order, or that makes an object,
- a loop whose turns are short: it may run in lanes,
- calls in different blocks, or of functions with a result of two words.

The hooks of the memory strategy (`mem_*`), generators and bodies a debugger or
a coverage run looks at are left alone.

## Working on it

From this directory, with `coil-stdlib` beside `coil-lang`:

```sh
coil test tests --root src --root ../mir/src --root ../../../coil-stdlib/src
cargo build --release -p coil
cargo build --release -p compiler --example mir_section
python3 tools/compare.py --every 40        # seconds; without it, minutes
python3 tools/loops.py /tmp/loops --count 100 --seed 1   # random loops
python3 tools/compare.py /tmp/loops
python3 tools/cuts.py /tmp/cuts --count 100 --seed 1     # random strings cut apart
python3 tools/calls.py /tmp/calls --count 100 --seed 1   # random small objects across calls
python3 tools/trees.py /tmp/calls --count 100 --seed 1   # random trees, read and kept
python3 tools/parts.py /tmp/calls --count 100 --seed 1   # random writes to parts of objects with more owners
python3 ../link/tools/compare.py /tmp/calls --opt
python3 tools/compare.py --cost ../../examples/perf/nbody.coil
```

`compare.py` compiles the corpus with the Rust compiler at `-O 0`, runs each
program with and without these passes, and compares what it prints, how it ends
and what it leaves on the heap. `--cost` counts instructions instead, next to
those of the Rust compiler's own passes.

`opt::host` is generated from `target/release/examples/mir_section effects`;
`compare.py` says when it is not current.

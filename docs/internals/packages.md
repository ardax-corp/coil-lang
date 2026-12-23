# Packages and namespace prefixes

`--root DIR` makes one namespace: a module is named by its path under the
root that holds it, and every file can import every module. `--package
NAME=DIR` and `--dep [FROM/]NAME[:PREFIX]` give each dependency its own view
instead. spool passes them for every project with linked dependencies; the
`prefix` key of a `[dependencies]` entry becomes `:PREFIX`.

Code: `compiler/src/packages.rs` (the model, the resolution rules, unit
tests), `compiler/src/pipeline_packages.rs` (the pipeline's lookups), the
qualified-path pass at the top of `Pipeline::resolve_reexports`, and
`RootFlags::install_packages` in `coil-args` (the flags, installed once per
process for every pipeline). End to end: `tests/packages_cli.rs`.

## Views

| File in | Sees, unprefixed | Sees under a prefix |
|---------|------------------|---------------------|
| the project (`--root` dirs) | its own modules, each `--dep NAME` | each `--dep NAME:PREFIX` |
| package `P` | its own modules, each `--dep P/NAME`, and every package `P` does not declare | each `--dep P/NAME:PREFIX` |

The project sees no package it does not declare (a dependency's dependencies
stay its own). A package that declares nothing still finds the stdlib: most
libraries never list it. A `use` of an unprefixed path that two visible
packages provide is an error, and so is a bare prefix (`use stdlib;`).
A package seen unprefixed also answers to its own name: `use greet::hello` is
module `hello` of package `greet`, the same module as `use hello`. A module
whose path really is `greet::hello` wins, and a prefix replaces the name.
Virtual modules (`io::Stream`, `string`, …) and embedded modules are not in
any package and resolve as before.

## One name per module

The compiler still names each module once. A package the project imports
under a prefix has its modules named with it (`stdlib::io::sync`); every
other package's modules keep their path. When the pipeline keeps a parsed
file (`keep_ast`) it rewrites each `use` path to that name
(`Packages::canonical_use`), and each run of `resolve_reexports` rewrites
module-qualified paths (`io::sync::println(…)`, `json::Value`) the same way,
through the `RenamedPaths` machinery the re-export rewrite uses. Everything
after discovery sees plain paths, and a type from a package is one type in
every package that imports it.

Two different files that would get one name are an error that asks for a
prefix (`Packages::target`): a package's module named like a project module,
or two unprefixed packages that each provide a module under the same path to
different users.

Scoped grants match module names, so spool scopes a prefixed package's
`[comptime]` grants as `PREFIX::module=`.

## Macro output

A macro's output joins the caller's file, but its module paths are the
provider's: `io::sync::println` in a library's macro means the stdlib's
module even where the project imports the stdlib under a prefix. Before the
output is spliced (`name_output_paths` in `pipeline_macros.rs`), its `use`
items and qualified paths get the build's names as the provider's package
sees them (`Packages::view_use`); a path the provider's view does not have is
read in the caller's. Text the output copied from the caller (the item a
derive or attribute macro rewrites, a function macro's arguments) is read
the other way round, caller first. A rewritten path's text is owned by the
file's `RenamedPaths` with no spelling to restore, so the caller's own pass
in `resolve_reexports` leaves it as it is.

## Tools

- `coil lsp` (spool passes the flags): go-to-definition follows the checker;
  module and macro hover look a `use` path up through the file's view
  (`Pipeline::import_target`), and import rows and quick fixes spell a module
  the way the file would import it (`Pipeline::import_spelling`), scanning
  the package directories too (`Pipeline::module_dirs`).
- `coil doc` documents each `--root NAME=DIR` as a library under its own,
  unprefixed names. `--dep [FROM/]NAME:PREFIX` records that FROM (the
  project when left out) imports NAME under PREFIX: FROM's docs link
  `PREFIX::io::sync` into NAME and reach NAME through the prefix only, and
  `coil doc show PREFIX::…` looks in NAME. In `coil-doc.toml` a library's
  `prefixes` table does the same (`stdlib = "stdlib"`).

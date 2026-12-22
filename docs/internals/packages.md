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

## Limits

- `coil lsp` takes the flags, but go-to-definition and hover look modules up
  through the roots only, not the packages.
- `coil doc` (`coil-doc`) keeps its own `--root [NAME=]DIR` and documents
  packages under their unprefixed names.
- Macro output is not rewritten: a package's macro that spells a module path
  in its output gets the caller's view.

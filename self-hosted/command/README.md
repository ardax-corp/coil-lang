# command

Command lines: what a program takes, how that is read, its help and what a shell completes of it.
It knows nothing of the compiler, so a tool can have its own command line from it.

- `command::model` has a `Command` with its flags, words and commands in it.
- `command::table` is the one of `coil`. A new flag of the compiler goes there, and nowhere else:
  what is not in it is a mistake. So a flag for what this compiler cannot do yet is not in it.
- `command::parse` reads arguments by it: `--flag value`, `--flag=value`, `-f value`, `-fvalue`,
  several letters in one, and what follows `--`.
- `command::help` writes what `--help` prints.
- `command::shells` writes the completion scripts for bash, zsh, fish, PowerShell, elvish, nushell
  and Clink.
- `command::spec` reads a `Command` as text. A tool that `coil` runs says its own with
  `--completion-spec`, and `coil completions SHELL --spec FILE` writes the script for any program.
- `command::tools` finds and runs the programs behind `coil fmt`, `lsp`, `doc`, `verify` and
  `wire`: beside `coil`, in `$COIL_HOME/bin` (`~/.coil/bin`) or in `PATH`.
- `command::front` answers what needs no compiler: mistakes, `--help`, `--version`, `completions`
  and those programs.

`native::driver` makes of the rest what the compiler does.

    coil test -A --root src --root ../../../coil-stdlib/src tests

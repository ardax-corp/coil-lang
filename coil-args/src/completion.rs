//! Shell completion scripts for `coil` and tools that describe their
//! command line to it (`spool`).
//!
//! The scripts come from a clap [`Command`]: clap_complete renders bash,
//! zsh, fish, PowerShell and elvish, clap_complete_nushell renders nushell,
//! and [`clink`] renders a Clink argmatcher for Windows `cmd`.
//!
//! A command line can also travel as a *spec*, plain text with one record
//! per line, so that a command defined somewhere else gets the same
//! completions: the helper binaries `coil` re-execs (`coil-test`,
//! `coil-verify`, `coil-lsp`) print theirs with [`SPEC_FLAG`], and a tool
//! written in Coil hands its own to `coil completions SHELL --spec FILE`.
//! Fields are separated by tabs; `PATH` is the subcommand path below the
//! root, words separated by spaces (empty for the root):
//!
//! ```text
//! cmd    PATH  ABOUT                       a command (the root first: its name is PATH)
//! alias  PATH  NAME                        another name for the command at PATH
//! flag   PATH  LONG  SHORT  VALUE  HINT  HELP
//! arg    PATH  NAME  HINT  MANY  HELP      a positional (MANY: 1 when it repeats)
//! like   PATH  OTHER                       PATH takes the flags and positionals coil's
//!                                          own OTHER command takes (`like  test  test`)
//! ```
//!
//! `LONG` is without its dashes and `SHORT` one character; either may be
//! empty. `VALUE` names the flag's value, empty for a switch. `HINT` is
//! empty, `file`, `dir`, `exe` or `values:a,b,c`. Blank lines and lines
//! starting with `#` are ignored.

use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::{Arg, ArgAction, Command, ValueEnum, ValueHint};

/// The flag a helper binary answers with its spec (first argument; after
/// `mutate` for `coil-test mutate`).
pub const SPEC_FLAG: &str = "--completion-spec";

/// The shells `coil completions` writes a script for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    #[value(alias = "pwsh")]
    Powershell,
    Elvish,
    #[value(alias = "nu")]
    Nushell,
    /// Windows `cmd` with Clink
    #[value(alias = "cmd")]
    Clink,
}

/// The completion script for `cmd` in `shell`, completing the program
/// `bin`.
pub fn render(shell: Shell, cmd: Command, bin: &str) -> String {
    let mut cmd = cmd.bin_name(bin.to_string());
    let mut out = Vec::new();
    match shell {
        Shell::Bash => clap_complete::generate(clap_complete::Shell::Bash, &mut cmd, bin, &mut out),
        Shell::Zsh => clap_complete::generate(clap_complete::Shell::Zsh, &mut cmd, bin, &mut out),
        Shell::Fish => clap_complete::generate(clap_complete::Shell::Fish, &mut cmd, bin, &mut out),
        Shell::Powershell => {
            clap_complete::generate(clap_complete::Shell::PowerShell, &mut cmd, bin, &mut out)
        }
        Shell::Elvish => clap_complete::generate(clap_complete::Shell::Elvish, &mut cmd, bin, &mut out),
        Shell::Nushell => clap_complete::generate(clap_complete_nushell::Nushell, &mut cmd, bin, &mut out),
        Shell::Clink => {
            cmd.build();
            out = clink(&cmd, bin).into_bytes();
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// --- spec: write -------------------------------------------------------------

fn field(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

fn first_line(s: Option<String>) -> String {
    s.and_then(|s| s.lines().next().map(str::to_string)).unwrap_or_default()
}

fn hint_of(arg: &Arg) -> String {
    if arg.is_hide_possible_values_set() {
        return String::new();
    }
    let values: Vec<String> = arg
        .get_possible_values()
        .iter()
        .filter(|v| !v.is_hide_set())
        .map(|v| v.get_name().to_string())
        .collect();
    if !values.is_empty() {
        return format!("values:{}", values.join(","));
    }
    match arg.get_value_hint() {
        ValueHint::FilePath | ValueHint::AnyPath => "file".to_string(),
        ValueHint::DirPath => "dir".to_string(),
        ValueHint::ExecutablePath | ValueHint::CommandName => "exe".to_string(),
        _ => String::new(),
    }
}

fn takes_value(arg: &Arg) -> bool {
    arg.get_action().takes_values() && arg.get_num_args().is_none_or(|n| n.takes_values())
}

fn many(arg: &Arg) -> bool {
    matches!(arg.get_action(), ArgAction::Append) || arg.get_num_args().is_some_and(|n| n.max_values() > 1)
}

/// `cmd` (and its visible subcommands) as a spec.
pub fn write_spec(cmd: &Command) -> String {
    let mut out = String::new();
    write_command(cmd, &[], &mut out);
    out
}

fn write_command(cmd: &Command, path: &[&str], out: &mut String) {
    let p = path.join(" ");
    let about = first_line(cmd.get_about().map(|s| s.to_string()));
    if path.is_empty() {
        out.push_str(&format!("cmd\t{}\t{}\n", field(cmd.get_name()), field(&about)));
    } else {
        out.push_str(&format!("cmd\t{p}\t{}\n", field(&about)));
    }
    for alias in cmd.get_visible_aliases() {
        out.push_str(&format!("alias\t{p}\t{}\n", field(alias)));
    }
    for arg in cmd.get_arguments() {
        if arg.is_hide_set() {
            continue;
        }
        let help = field(&first_line(arg.get_help().map(|s| s.to_string())));
        if arg.is_positional() {
            let name = arg
                .get_value_names()
                .and_then(|v| v.first().map(|s| s.to_string()))
                .unwrap_or_else(|| arg.get_id().to_string());
            let many = if many(arg) { "1" } else { "0" };
            out.push_str(&format!("arg\t{p}\t{}\t{}\t{many}\t{help}\n", field(&name), hint_of(arg)));
            continue;
        }
        let long = arg.get_long().unwrap_or("");
        let short = arg.get_short().map(|c| c.to_string()).unwrap_or_default();
        if long.is_empty() && short.is_empty() {
            continue;
        }
        let (value, hint) = if takes_value(arg) {
            let name = arg
                .get_value_names()
                .and_then(|v| v.first().map(|s| s.to_string()))
                .unwrap_or_else(|| arg.get_id().to_string().to_uppercase());
            (name, hint_of(arg))
        } else {
            (String::new(), String::new())
        };
        out.push_str(&format!("flag\t{p}\t{long}\t{short}\t{}\t{hint}\t{help}\n", field(&value)));
    }
    for sub in cmd.get_subcommands() {
        if sub.is_hide_set() {
            continue;
        }
        let mut deeper = path.to_vec();
        deeper.push(sub.get_name());
        write_command(sub, &deeper, out);
    }
}

// --- spec: read ----------------------------------------------------------------

/// One command of a spec while it is read: built into a clap [`Command`]
/// once every line is in.
#[derive(Default)]
struct Node {
    name: String,
    about: String,
    aliases: Vec<String>,
    args: Vec<Arg>,
    like: Option<String>,
    subs: Vec<Node>,
}

impl Node {
    fn at(&mut self, path: &[&str]) -> Result<&mut Node, String> {
        let mut node = self;
        for word in path {
            let i = node
                .subs
                .iter()
                .position(|s| s.name == *word)
                .ok_or_else(|| format!("`{}` is used before its `cmd` line", path.join(" ")))?;
            node = &mut node.subs[i];
        }
        Ok(node)
    }

    fn build(self, base: Option<&Command>) -> Result<Command, String> {
        // The spec lists every command and flag itself: clap adds neither
        // a `help` subcommand nor, when the spec has one, `--help`.
        let mut cmd = Command::new(self.name.clone()).disable_help_subcommand(true);
        if self.args.iter().any(|a| a.get_id() == "help") {
            cmd = cmd.disable_help_flag(true);
        }
        if !self.about.is_empty() {
            cmd = cmd.about(self.about);
        }
        for alias in self.aliases {
            cmd = cmd.visible_alias(alias);
        }
        if let Some(other) = &self.like {
            let base = base.ok_or("a `like` line needs a command to copy from")?;
            let from = find(base, other).ok_or_else(|| format!("`like`: there is no `{other}` to copy"))?;
            for arg in from.get_arguments() {
                if arg.get_id() != "help" && arg.get_id() != "version" {
                    cmd = cmd.arg(arg.clone());
                }
            }
        }
        for arg in self.args {
            cmd = cmd.arg(arg);
        }
        for sub in self.subs {
            cmd = cmd.subcommand(sub.build(base)?);
        }
        Ok(cmd)
    }
}

/// The command at the space-separated `path` below `root`.
pub fn find<'a>(root: &'a Command, path: &str) -> Option<&'a Command> {
    let mut cmd = root;
    for word in path.split(' ').filter(|w| !w.is_empty()) {
        cmd = cmd.find_subcommand(word)?;
    }
    Some(cmd)
}

fn split_path(p: &str) -> Vec<&str> {
    p.split(' ').filter(|w| !w.is_empty()).collect()
}

fn with_hint(mut arg: Arg, hint: &str) -> Result<Arg, String> {
    match hint {
        "" => {}
        "file" => arg = arg.value_hint(ValueHint::FilePath),
        "dir" => arg = arg.value_hint(ValueHint::DirPath),
        "exe" => arg = arg.value_hint(ValueHint::ExecutablePath),
        _ => {
            let Some(list) = hint.strip_prefix("values:") else {
                return Err(format!("unknown hint `{hint}`"));
            };
            let values: Vec<PossibleValue> = list.split(',').filter(|v| !v.is_empty()).map(|v| PossibleValue::new(v.to_string())).collect();
            arg = arg.value_parser(PossibleValuesParser::new(values));
        }
    }
    Ok(arg)
}

/// The command a spec describes. `base` resolves its `like` lines (coil's
/// own command line, for a tool that forwards to it).
pub fn read_spec(text: &str, base: Option<&Command>) -> Result<Command, String> {
    let mut root: Option<Node> = None;
    for (n, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        let get = |i: usize| f.get(i).copied().unwrap_or("");
        let fail = |msg: String| format!("spec line {}: {msg}", n + 1);
        let kind = get(0);
        if kind == "cmd" && root.is_none() {
            if get(1).is_empty() {
                return Err(fail("the first `cmd` line names the program".into()));
            }
            root = Some(Node { name: get(1).to_string(), about: get(2).to_string(), ..Node::default() });
            continue;
        }
        let Some(top) = root.as_mut() else {
            return Err(fail("the spec must start with the program's `cmd` line".into()));
        };
        let path = split_path(get(1));
        match kind {
            "cmd" => {
                let Some((last, parent)) = path.split_last() else {
                    return Err(fail("`cmd` needs a path".into()));
                };
                let node = top.at(parent).map_err(fail)?;
                if !node.subs.iter().any(|s| s.name == *last) {
                    node.subs.push(Node { name: last.to_string(), about: get(2).to_string(), ..Node::default() });
                }
            }
            "alias" => top.at(&path).map_err(fail)?.aliases.push(get(2).to_string()),
            "like" => top.at(&path).map_err(fail)?.like = Some(get(2).to_string()),
            "flag" => {
                let (long, short, value, hint, help) = (get(2), get(3), get(4), get(5), get(6));
                if long.is_empty() && short.is_empty() {
                    return Err(fail("a flag needs a long or a short name".into()));
                }
                let mut arg = Arg::new(if long.is_empty() { short.to_string() } else { long.to_string() });
                if !long.is_empty() {
                    arg = arg.long(long.to_string());
                }
                if let Some(c) = short.chars().next() {
                    arg = arg.short(c);
                }
                if value.is_empty() {
                    arg = arg.action(ArgAction::SetTrue);
                } else {
                    arg = with_hint(arg.action(ArgAction::Set).value_name(value.to_string()), hint).map_err(fail)?;
                }
                if !help.is_empty() {
                    arg = arg.help(help.to_string());
                }
                top.at(&path).map_err(fail)?.args.push(arg);
            }
            "arg" => {
                let (name, hint, many, help) = (get(2), get(3), get(4), get(5));
                if name.is_empty() {
                    return Err(fail("a positional needs a name".into()));
                }
                let mut arg = Arg::new(name.to_string()).value_name(name.to_string());
                arg = if many == "1" { arg.num_args(0..).action(ArgAction::Append) } else { arg.action(ArgAction::Set) };
                arg = with_hint(arg, hint).map_err(fail)?;
                if !help.is_empty() {
                    arg = arg.help(help.to_string());
                }
                top.at(&path).map_err(fail)?.args.push(arg);
            }
            other => return Err(fail(format!("unknown record `{other}`"))),
        }
    }
    root.ok_or_else(|| "the spec is empty".to_string())?.build(base)
}

/// Replaces the flags and positionals of the subcommand `name` of `cmd`
/// (a list forwarded to a helper) with those of `with`, the helper's own
/// command line.
pub fn replace_args(cmd: Command, name: &str, with: &Command) -> Command {
    cmd.mut_subcommand(name, |sub| {
        let mut fresh = Command::new(sub.get_name().to_string());
        if let Some(about) = sub.get_about() {
            fresh = fresh.about(about.clone());
        }
        for alias in sub.get_visible_aliases() {
            fresh = fresh.visible_alias(alias.to_string());
        }
        for arg in with.get_arguments() {
            if arg.get_id() != "help" && arg.get_id() != "version" {
                fresh = fresh.arg(arg.clone());
            }
        }
        fresh
    })
}

// --- clink ---------------------------------------------------------------------

fn lua(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' | '\t' => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn lua_values(arg: &Arg) -> String {
    let values: Vec<String> = arg
        .get_possible_values()
        .iter()
        .filter(|v| !v.is_hide_set())
        .map(|v| lua(v.get_name()))
        .collect();
    if !values.is_empty() {
        return format!("{{{}}}", values.join(", "));
    }
    match arg.get_value_hint() {
        ValueHint::DirPath => "clink.dirmatches".to_string(),
        ValueHint::Unknown | ValueHint::FilePath | ValueHint::AnyPath | ValueHint::ExecutablePath => {
            "clink.filematches".to_string()
        }
        _ => "{}".to_string(),
    }
}

/// A Clink (Windows `cmd`) argmatcher script for `cmd`: subcommands, their
/// flags with descriptions, and values for the flags that take one.
fn clink(cmd: &Command, bin: &str) -> String {
    let mut out = format!(
        "-- Clink completions for {bin} (cmd.exe). Generated by `{bin} completions clink`.\n\
         -- Put this file in a Clink scripts directory (`clink info` lists them).\n"
    );
    let mut decls = String::new();
    let mut root = String::new();
    clink_body(cmd, &format!("clink.argmatcher({})", lua(bin)), &mut root, &mut 0, &mut decls);
    out.push_str(&decls);
    out.push_str(&root);
    out
}

/// Writes the argmatcher for `cmd` into `body`, starting with `head`; the
/// matchers of its subcommands go into `decls` first, as locals it links to.
fn clink_body(cmd: &Command, head: &str, body: &mut String, next: &mut usize, decls: &mut String) {
    let mut subs = Vec::new();
    for sub in cmd.get_subcommands() {
        if sub.is_hide_set() || sub.get_name() == "help" {
            continue;
        }
        *next += 1;
        let name = format!("m{next}");
        let mut sub_body = String::new();
        clink_body(sub, &format!("local {name} = clink.argmatcher()"), &mut sub_body, next, decls);
        decls.push_str(&sub_body);
        let mut names = vec![sub.get_name().to_string()];
        names.extend(sub.get_visible_aliases().map(str::to_string));
        subs.push((names, name, first_line(sub.get_about().map(|s| s.to_string()))));
    }
    let mut flags = Vec::new();
    let mut descs = Vec::new();
    let mut positional = None;
    for arg in cmd.get_arguments() {
        if arg.is_hide_set() {
            continue;
        }
        if arg.is_positional() {
            positional.get_or_insert_with(|| lua_values(arg));
            continue;
        }
        let help = first_line(arg.get_help().map(|s| s.to_string()));
        let mut spellings = Vec::new();
        if let Some(l) = arg.get_long() {
            spellings.push(format!("--{l}"));
        }
        if let Some(s) = arg.get_short() {
            spellings.push(format!("-{s}"));
        }
        for s in spellings {
            if takes_value(arg) {
                flags.push(format!("{} .. clink.argmatcher():addarg({})", lua(&s), lua_values(arg)));
            } else {
                flags.push(lua(&s));
            }
            if !help.is_empty() {
                descs.push(format!("[{}] = {}", lua(&s), lua(&help)));
            }
        }
    }
    body.push_str(head);
    body.push('\n');
    let mut first: Vec<String> = Vec::new();
    for (names, matcher, about) in &subs {
        for n in names {
            first.push(format!("{} .. {matcher}", lua(n)));
            if !about.is_empty() {
                descs.push(format!("[{}] = {}", lua(n), lua(about)));
            }
        }
    }
    if !first.is_empty() {
        body.push_str(&format!("    :addarg({{{}}})\n", first.join(", ")));
    } else if let Some(values) = positional {
        body.push_str(&format!("    :addarg({values})\n    :loop()\n"));
    }
    if !flags.is_empty() {
        body.push_str(&format!("    :addflags({{{}}})\n", flags.join(", ")));
    }
    if !descs.is_empty() {
        body.push_str(&format!("    :adddescriptions({{{}}})\n", descs.join(", ")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Command {
        Command::new("tool")
            .about("A tool")
            .arg(Arg::new("verbose").short('v').long("verbose").action(ArgAction::SetTrue).help("Say more"))
            .subcommand(
                Command::new("build")
                    .about("Build it\nmore text")
                    .visible_alias("b")
                    .arg(
                        Arg::new("level")
                            .long("level")
                            .value_name("LEVEL")
                            .value_parser(["fast", "small"])
                            .help("How"),
                    )
                    .arg(Arg::new("out").short('o').value_name("PATH").value_hint(ValueHint::FilePath))
                    .arg(Arg::new("files").value_name("FILE").num_args(0..).action(ArgAction::Append)),
            )
    }

    #[test]
    fn spec_round_trips() {
        let text = write_spec(&sample());
        assert!(text.starts_with("cmd\ttool\tA tool\n"), "{text}");
        assert!(text.contains("cmd\tbuild\tBuild it\n"), "{text}");
        assert!(text.contains("alias\tbuild\tb\n"), "{text}");
        assert!(text.contains("flag\tbuild\tlevel\t\tLEVEL\tvalues:fast,small\tHow\n"), "{text}");
        assert!(text.contains("flag\tbuild\t\to\tPATH\tfile\t\n"), "{text}");
        assert!(text.contains("arg\tbuild\tFILE\t\t1\t\n"), "{text}");
        let back = read_spec(&text, None).unwrap();
        assert_eq!(write_spec(&back), text);
    }

    #[test]
    fn like_copies_base_args() {
        let spec = "cmd\twrap\tWraps tool\ncmd\tmake\tBuild through tool\nlike\tmake\tbuild\nflag\tmake\tjit\t\t\t\tOwn flag\n";
        let cmd = read_spec(spec, Some(&sample())).unwrap();
        let make = find(&cmd, "make").unwrap();
        let ids: Vec<&str> = make.get_arguments().map(|a| a.get_id().as_str()).collect();
        assert_eq!(ids, ["level", "out", "files", "jit"]);
    }

    #[test]
    fn a_spec_may_have_its_own_help_command_and_flag() {
        let spec = "cmd\ttool\t\nflag\t\thelp\th\t\t\tShow help\ncmd\thelp\tShow help\ncmd\tcache\t\ncmd\tcache gc\t\n";
        for shell in Shell::value_variants() {
            let script = render(*shell, read_spec(spec, None).unwrap(), "tool");
            assert!(script.contains("gc"), "{shell:?}: {script}");
        }
    }

    #[test]
    fn spec_errors_name_the_line() {
        assert!(read_spec("flag\t\tx\t\t\t\t\n", None).unwrap_err().contains("line 1"));
        assert!(read_spec("cmd\tt\t\nflag\tnope\tx\t\t\t\t\n", None).unwrap_err().contains("line 2"));
        assert!(read_spec("cmd\tt\t\nwhat\t\n", None).unwrap_err().contains("unknown record"));
        assert!(read_spec("cmd\tt\t\nlike\t\tbuild\n", None).is_err());
    }

    #[test]
    fn every_shell_completes_flags_and_subcommands() {
        for shell in Shell::value_variants() {
            let script = render(*shell, sample(), "tool");
            assert!(script.contains("build"), "{shell:?}: {script}");
            assert!(script.contains("level"), "{shell:?}: {script}");
        }
        let clink = render(Shell::Clink, sample(), "tool");
        assert!(clink.contains("clink.argmatcher(\"tool\")"), "{clink}");
        assert!(clink.contains("{\"fast\", \"small\"}"), "{clink}");
    }

    #[test]
    fn replace_args_swaps_a_forwarding_list() {
        let outer = Command::new("coil").subcommand(
            Command::new("test").arg(Arg::new("args").num_args(0..).trailing_var_arg(true).allow_hyphen_values(true)),
        );
        let helper = Command::new("coil-test").arg(Arg::new("seed").long("seed").value_name("N"));
        let cmd = replace_args(outer, "test", &helper);
        let test = find(&cmd, "test").unwrap();
        let spec = write_spec(test);
        assert!(spec.contains("flag\t\tseed\t\tN\t\t\n"), "{spec}");
        assert!(!spec.contains("arg\t"), "{spec}");
    }
}

//! `coil doc --check`: files that do not parse, and `a::b` references in
//! docs that name nothing documented.

use crate::library::BuiltLibrary;
use crate::model::{DocSet, Docs, Item};

/// One line per problem: `file:line: message`.
pub fn check(libs: &[BuiltLibrary], set: &DocSet) -> Vec<String> {
    let mut out = Vec::new();
    for lib in libs {
        for (file, msg) in &lib.errors {
            out.push(format!("{file}: does not parse: {msg}"));
        }
    }
    for lib in &set.libraries {
        for m in &lib.modules {
            for r in broken(&m.docs) {
                out.push(format!("{} (module docs): `{r}` names nothing documented", m.path));
            }
            for it in &m.items {
                item(it, &mut out);
                for mem in &it.members {
                    item(mem, &mut out);
                }
            }
        }
    }
    out
}

fn item(it: &Item, out: &mut Vec<String>) {
    for r in broken(&it.docs) {
        out.push(format!("{}:{}: `{r}` in the docs of `{}` names nothing documented", it.source.file, it.source.line, it.name));
    }
}

/// Inline code outside fences that is a path (`a::b`) and was not linked.
fn broken(d: &Docs) -> Vec<String> {
    let mut out = Vec::new();
    let mut texts = vec![d.summary_linked.as_str(), d.body_linked.as_str()];
    texts.extend(d.sections.iter().map(|s| s.linked.as_str()));
    for text in texts {
        let mut fence = false;
        for line in text.lines() {
            if line.trim_start().starts_with("```") {
                fence = !fence;
                continue;
            }
            if fence {
                continue;
            }
            let mut rest = line;
            while let Some(at) = rest.find('`') {
                let Some(end) = rest[at + 1..].find('`') else { break };
                let code = &rest[at + 1..at + 1 + end];
                let linked = rest[..at].ends_with('[') && rest[at + end + 2..].starts_with("](");
                if !linked && is_path(code) {
                    out.push(code.to_owned());
                }
                rest = &rest[at + end + 2..];
            }
        }
    }
    out
}

fn is_path(code: &str) -> bool {
    let c = code.trim_end_matches("()").trim_end_matches('!');
    c.contains("::") && c.split("::").all(|seg| !seg.is_empty() && seg.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_'))
}

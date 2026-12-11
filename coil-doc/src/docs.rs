//! `///` text: summary, body and `# Section`s (rustdoc style), code
//! examples (the fence rules `coil test` runs doc-tests by), and inline
//! `code` turned into links.

use parser::doc_examples::{self, ExampleMode};

use crate::model::{Docs, Example, Section};

/// Split docs into summary, body and sections.
pub fn split(raw: &str) -> (String, String, Vec<(String, String)>) {
    let mut sections: Vec<(String, Vec<&str>)> = Vec::new();
    let mut body: Vec<&str> = Vec::new();
    let mut fence = false;
    for line in raw.lines() {
        if line.trim_start().starts_with("```") {
            fence = !fence;
        }
        if !fence && let Some(title) = heading(line) {
            sections.push((title.to_owned(), Vec::new()));
            continue;
        }
        match sections.last_mut() {
            Some((_, lines)) => lines.push(line),
            None => body.push(line),
        }
    }
    let body = body.join("\n").trim().to_owned();
    let mut paras = split_paragraphs(&body);
    let summary = if paras.is_empty() { String::new() } else { paras.remove(0) };
    // Lines of the first paragraph joined with one space (runs of spaces
    // inside a line stay: they may be inside `code`).
    let summary = summary.lines().map(str::trim).collect::<Vec<_>>().join(" ").trim().to_owned();
    let rest = paras.join("\n\n").trim().to_owned();
    let sections = sections.into_iter().map(|(t, l)| (t, l.join("\n").trim().to_owned())).collect();
    (summary, rest, sections)
}

/// `# Title` outside code: a section heading.
fn heading(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('#')?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let t = rest.trim();
    (!t.is_empty()).then_some(t)
}

/// Paragraphs split on blank lines (a line of only whitespace counts).
fn split_paragraphs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                out.push(cur.join("\n"));
                cur.clear();
            } else if !out.is_empty() {
                // Keep blank runs inside the body as one separator.
            }
        } else {
            cur.push(line);
        }
    }
    if !cur.is_empty() {
        out.push(cur.join("\n"));
    }
    if out.is_empty() && !text.is_empty() {
        out.push(text.to_owned());
    }
    // Rejoin text that spans code fences: a blank line inside a fence does
    // not end a paragraph.
    let mut merged: Vec<String> = Vec::new();
    let mut open = false;
    for p in out {
        if open {
            let last = merged.last_mut().unwrap();
            last.push_str("\n\n");
            last.push_str(&p);
        } else {
            merged.push(p.clone());
        }
        let fences = p.lines().filter(|l| l.trim_start().starts_with("```")).count();
        if fences % 2 == 1 {
            open = !open;
        }
    }
    merged
}

fn mode_name(mode: ExampleMode) -> &'static str {
    match mode {
        ExampleMode::Run => "run",
        ExampleMode::NoRun => "no_run",
        ExampleMode::ShouldPanic => "should_panic",
        ExampleMode::CompileFail => "compile_fail",
        ExampleMode::Ignore => "ignore",
    }
}

/// The coil examples in `raw`.
pub fn examples(raw: &str) -> Vec<Example> {
    let lines: Vec<&str> = raw.lines().collect();
    doc_examples::examples(&lines)
        .into_iter()
        .map(|e| Example {
            mode: mode_name(e.mode).to_owned(),
            code: e.lines.iter().filter(|l| !doc_examples::is_hidden_line(l)).copied().collect::<Vec<_>>().join("\n"),
            program: e.program(),
        })
        .collect()
}

/// Rewrite inline `code` outside fences and existing links as
/// `[`code`](item:<id>)` when `resolve` knows it. Returns the text and the
/// ids it linked, in order.
pub fn link(md: &str, resolve: &mut dyn FnMut(&str) -> Option<String>) -> (String, Vec<String>) {
    let mut out = Vec::new();
    let mut mentions = Vec::new();
    let mut fence = false;
    for line in md.split('\n') {
        if line.trim_start().starts_with("```") {
            fence = !fence;
            out.push(line.to_owned());
            continue;
        }
        if fence {
            out.push(line.to_owned());
            continue;
        }
        out.push(link_line(line, resolve, &mut mentions));
    }
    (out.join("\n"), mentions)
}

fn link_line(line: &str, resolve: &mut dyn FnMut(&str) -> Option<String>, mentions: &mut Vec<String>) -> String {
    let mut out = String::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // An existing link `[text](url)` stays as written.
        if bytes[i] == b'['
            && let Some(close) = line[i..].find("](")
            && let Some(end) = line[i + close..].find(')')
            && !line[i + 1..i + close].contains('[')
        {
            let stop = i + close + end + 1;
            out.push_str(&line[i..stop]);
            i = stop;
            continue;
        }
        if bytes[i] == b'`'
            && let Some(end) = line[i + 1..].find('`')
        {
            let code = &line[i + 1..i + 1 + end];
            let whole = &line[i..i + end + 2];
            match (!code.is_empty()).then(|| resolve(code)).flatten() {
                Some(target) => {
                    out.push_str(&format!("[{whole}](item:{target})"));
                    mentions.push(target);
                }
                None => out.push_str(whole),
            }
            i += end + 2;
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Build [`Docs`] for `raw`, linking with `resolve`.
pub fn docs(raw: &str, resolve: &mut dyn FnMut(&str) -> Option<String>) -> Docs {
    let (summary, body, sections) = split(raw);
    let whole = link(raw, resolve).0;
    let mut mentions = Vec::new();
    let mut linked = |text: &str, mentions: &mut Vec<String>| {
        let (l, m) = link(text, resolve);
        mentions.extend(m);
        l
    };
    let summary_linked = linked(&summary, &mut mentions);
    let body_linked = linked(&body, &mut mentions);
    let sections = sections
        .into_iter()
        .map(|(title, markdown)| {
            let l = linked(&markdown, &mut mentions);
            Section { title, markdown, linked: l }
        })
        .collect();
    Docs { raw: raw.to_owned(), linked: whole, summary, summary_linked, body, body_linked, sections, examples: examples(raw), mentions }
}

#[cfg(test)]
#[path = "docs.tests.rs"]
mod tests;

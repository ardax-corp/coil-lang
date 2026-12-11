//! Doc Markdown for each output: `item:` links rewritten to URLs and
//! example fences normalized (Markdown themes), HTML with highlighted Coil
//! code, roff for man pages and ANSI text for the terminal.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// Fence tags that mark a Coil example.
const COIL_TAGS: &[&str] = &["", "coil", "ignore", "no_run", "should_panic", "compile_fail"];

/// Rewrite `](item:ID)` link targets with `url` (a link `url` does not know
/// becomes its text), turn example fence tags into `coil` and show hidden
/// `# ` lines, so every example can be copied and run as it is.
pub fn prepare(md: &str, url: &mut dyn FnMut(&str) -> Option<String>) -> String {
    let mut out = Vec::new();
    let mut fence: Option<String> = None;
    for line in md.split('\n') {
        let t = line.trim_start();
        if let Some(info) = t.strip_prefix("```") {
            let indent = &line[..line.len() - t.len()];
            match fence {
                None => {
                    let tag = info.trim().split([',', ' ']).next().unwrap_or("").to_owned();
                    let lang = if COIL_TAGS.contains(&tag.as_str()) { "coil" } else { tag.as_str() };
                    out.push(format!("{indent}```{lang}"));
                    fence = Some(tag);
                }
                Some(_) => {
                    out.push(line.to_owned());
                    fence = None;
                }
            }
            continue;
        }
        if let Some(tag) = &fence {
            if COIL_TAGS.contains(&tag.as_str()) {
                let ws = &line[..line.len() - t.len()];
                if t == "#" {
                    out.push(ws.to_owned());
                    continue;
                }
                if let Some(rest) = t.strip_prefix("# ") {
                    out.push(format!("{ws}{rest}"));
                    continue;
                }
            }
            out.push(line.to_owned());
            continue;
        }
        out.push(rewrite_links(line, url));
    }
    out.join("\n")
}

fn rewrite_links(line: &str, url: &mut dyn FnMut(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(at) = rest.find("](item:") {
        let Some(end) = rest[at..].find(')') else { break };
        let id = &rest[at + 7..at + end];
        // The link text starts at the matching `[`.
        let open = rest[..at].rfind('[').unwrap_or(0);
        match url(id) {
            Some(u) => {
                out.push_str(&rest[..at]);
                out.push_str("](");
                out.push_str(&u);
                out.push(')');
            }
            None => {
                out.push_str(&rest[..open]);
                out.push_str(&rest[open + 1..at]);
            }
        }
        rest = &rest[at + end + 1..];
    }
    out.push_str(rest);
    out
}

/// Strip links (keep their text), backticks and extra whitespace.
pub fn plain(md: &str) -> String {
    let mut out = String::new();
    let mut rest = md;
    while let Some(open) = rest.find('[') {
        let Some(close) = rest[open..].find("](") else { break };
        let Some(end) = rest[open + close..].find(')') else { break };
        out.push_str(&rest[..open]);
        out.push_str(&rest[open + 1..open + close]);
        rest = &rest[open + close + end + 1..];
    }
    out.push_str(rest);
    out.replace('`', "").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Drop link targets, keep link text and code.
pub fn unlink(md: &str) -> String {
    let mut out = String::new();
    let mut rest = md;
    while let Some(open) = rest.find('[') {
        let Some(close) = rest[open..].find("](") else { break };
        let Some(end) = rest[open + close..].find(')') else { break };
        out.push_str(&rest[..open]);
        out.push_str(&rest[open + 1..open + close]);
        rest = &rest[open + close + end + 1..];
    }
    out.push_str(rest);
    out
}

/// The first sentence: up to the first `.`, `!` or `?` followed by a space
/// or the end, not counting ones inside `code`.
pub fn first_sentence(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut code = false;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'`' {
            code = !code;
        } else if !code && matches!(b, b'.' | b'!' | b'?') && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) {
            return s[..=i].to_owned();
        }
    }
    s.to_owned()
}

fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_HEADING_ATTRIBUTES | Options::ENABLE_FOOTNOTES
}

/// Markdown to HTML; Coil code blocks highlighted, headings get ids.
pub fn to_html(md: &str) -> String {
    let mut events = Vec::new();
    let mut code: Option<String> = None;
    let mut code_lang = String::new();
    let mut heading: Option<(HeadingLevel, Option<String>, Vec<Event>)> = None;
    for ev in Parser::new_ext(md, options()) {
        match ev {
            Event::Start(Tag::CodeBlock(kind)) => {
                code_lang = match kind {
                    CodeBlockKind::Fenced(info) => info.split([',', ' ']).next().unwrap_or("").to_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                code = Some(String::new());
            }
            Event::Text(t) if code.is_some() => code.as_mut().unwrap().push_str(&t),
            Event::End(TagEnd::CodeBlock) => {
                let text = code.take().unwrap_or_default();
                let body = if COIL_TAGS.contains(&code_lang.as_str()) { highlight(&text) } else { escape(&text) };
                let lang = if code_lang.is_empty() { "coil".to_owned() } else { code_lang.clone() };
                events.push(Event::Html(format!("<pre class=\"code\" data-lang=\"{}\"><code>{body}</code></pre>\n", escape(&lang)).into()));
            }
            Event::Start(Tag::Heading { level, id, .. }) => heading = Some((level, id.map(|s| s.to_string()), Vec::new())),
            Event::End(TagEnd::Heading(_)) if heading.is_some() => {
                let (level, id, inner) = heading.take().unwrap();
                let mut text = String::new();
                let mut html = String::new();
                for e in &inner {
                    if let Event::Text(t) | Event::Code(t) = e {
                        text.push_str(t);
                    }
                }
                pulldown_cmark::html::push_html(&mut html, inner.into_iter());
                let id = id.unwrap_or_else(|| anchor(&text));
                let n = level as usize;
                events.push(Event::Html(format!("<h{n} id=\"{id}\"><a class=\"anchor\" href=\"#{id}\">{html}</a></h{n}>\n").into()));
            }
            e => match &mut heading {
                Some((_, _, inner)) => inner.push(e),
                None => events.push(e),
            },
        }
    }
    let mut out = String::new();
    pulldown_cmark::html::push_html(&mut out, events.into_iter());
    out
}

/// A heading's text as an id: lowercase, words joined with `-`.
pub fn anchor(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if (c.is_whitespace() || c == '-' || c == '_') && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_owned()
}

pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

const KEYWORDS: &[&str] = &[
    "fn", "let", "mut", "const", "static", "readonly", "if", "else", "while", "for", "in", "break", "continue", "return", "raise",
    "panic", "typeof", "comptime", "enum", "match", "default", "type", "use", "as", "mod", "extern", "class", "shared", "view",
    "impl", "pub", "new", "defer", "true", "false", "gen", "async", "await", "yield", "resume", "with", "where", "pure", "uses",
    "requires", "ensures", "invariant", "decreases", "trait", "test", "forall", "struct", "derive", "macro", "quote", "self",
    "result", "old", "loop", "unit", "void",
];

const PRIMITIVES: &[&str] = &["int", "float", "float32", "bool", "string", "char", "byte", "bytes", "unit", "never", "any"];

/// The kind of each token of Coil source, for highlighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tok {
    Plain,
    Keyword,
    Type,
    String,
    Number,
    Comment,
    Macro,
    Attr,
}

/// Split Coil source into highlighted runs.
pub fn tokens(src: &str) -> Vec<(Tok, &str)> {
    let b = src.as_bytes();
    let mut out: Vec<(Tok, &str)> = Vec::new();
    let mut i = 0;
    let mut plain_start = 0;
    while i < b.len() {
        let c = b[i];
        let start = i;
        let tok = if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            Tok::Comment
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            Tok::Comment
        } else if c == b'"' || c == b'\'' {
            i += 1;
            while i < b.len() && b[i] != c {
                if b[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i = (i + 1).min(b.len());
            Tok::String
        } else if c == b'#' && b.get(i + 1) == Some(&b'[') {
            while i < b.len() && b[i] != b']' {
                i += 1;
            }
            i = (i + 1).min(b.len());
            Tok::Attr
        } else if c.is_ascii_digit() {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || (b[i] == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit))) {
                i += 1;
            }
            Tok::Number
        } else if c.is_ascii_alphabetic() || c == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let word = &src[start..i];
            if b.get(i) == Some(&b'!') && b.get(i + 1) != Some(&b'=') {
                i += 1;
                Tok::Macro
            } else if KEYWORDS.contains(&word) {
                Tok::Keyword
            } else if PRIMITIVES.contains(&word) || word.starts_with(|ch: char| ch.is_ascii_uppercase()) {
                Tok::Type
            } else {
                i = start;
                Tok::Plain
            }
        } else {
            Tok::Plain
        };
        if tok == Tok::Plain {
            // Advance one char (or one identifier) as plain text.
            if i == start {
                if c.is_ascii_alphabetic() || c == b'_' {
                    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                        i += 1;
                    }
                } else {
                    i += src[i..].chars().next().map_or(1, char::len_utf8);
                }
            }
            continue;
        }
        if start > plain_start {
            out.push((Tok::Plain, &src[plain_start..start]));
        }
        out.push((tok, &src[start..i]));
        plain_start = i;
    }
    if b.len() > plain_start {
        out.push((Tok::Plain, &src[plain_start..]));
    }
    out
}

/// Coil source as HTML with `<span class="tok-...">` runs.
pub fn highlight(src: &str) -> String {
    let mut out = String::new();
    for (tok, text) in tokens(src) {
        let class = match tok {
            Tok::Plain => {
                out.push_str(&escape(text));
                continue;
            }
            Tok::Keyword => "kw",
            Tok::Type => "ty",
            Tok::String => "str",
            Tok::Number => "num",
            Tok::Comment => "com",
            Tok::Macro => "mac",
            Tok::Attr => "attr",
        };
        out.push_str(&format!("<span class=\"tok-{class}\">{}</span>", escape(text)));
    }
    out
}

/// Escape text for roff.
fn roff_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\e"),
            '-' => out.push_str("\\-"),
            _ => out.push(c),
        }
    }
    out
}

/// A line that starts with `.` or `'` would be read as a request.
fn roff_line(s: &str) -> String {
    if s.starts_with('.') || s.starts_with('\'') { format!("\\&{s}") } else { s.to_owned() }
}

/// Markdown to man(7) roff: headings as `.SS`, code as `.EX`, lists as `.IP`.
pub fn to_roff(md: &str) -> String {
    let mut out = String::new();
    let mut line = String::new();
    let mut code = false;
    let mut list_depth = 0usize;
    let mut cell = 0usize;
    let push_line = |out: &mut String, line: &mut String| {
        let t = line.trim();
        if !t.is_empty() {
            out.push_str(&roff_line(t));
            out.push('\n');
        }
        line.clear();
    };
    for ev in Parser::new_ext(md, options()) {
        match ev {
            Event::Start(Tag::Heading { .. }) => {
                push_line(&mut out, &mut line);
                line.push_str(".SS ");
            }
            Event::End(TagEnd::Heading(_)) => {
                out.push_str(line.trim());
                out.push('\n');
                line.clear();
            }
            Event::Start(Tag::Paragraph) => {
                push_line(&mut out, &mut line);
                if list_depth == 0 {
                    out.push_str(".PP\n");
                }
            }
            Event::End(TagEnd::Paragraph) => push_line(&mut out, &mut line),
            Event::Start(Tag::CodeBlock(_)) => {
                push_line(&mut out, &mut line);
                out.push_str(".PP\n.RS 4\n.EX\n");
                code = true;
            }
            Event::End(TagEnd::CodeBlock) => {
                out.push_str(".EE\n.RE\n");
                code = false;
            }
            Event::Text(t) if code => {
                for l in t.lines() {
                    out.push_str(&roff_line(&roff_escape(l)));
                    out.push('\n');
                }
            }
            Event::Start(Tag::List(_)) => {
                push_line(&mut out, &mut line);
                list_depth += 1;
            }
            Event::End(TagEnd::List(_)) => {
                push_line(&mut out, &mut line);
                list_depth -= 1;
            }
            Event::Start(Tag::Item) => {
                push_line(&mut out, &mut line);
                out.push_str(".IP \\(bu 2\n");
            }
            Event::End(TagEnd::Item) => push_line(&mut out, &mut line),
            Event::Start(Tag::Table(_)) => {
                push_line(&mut out, &mut line);
            }
            Event::Start(Tag::TableHead) | Event::Start(Tag::TableRow) => cell = 0,
            Event::End(TagEnd::TableHead) | Event::End(TagEnd::TableRow) => {
                out.push_str(".IP\n");
                push_line(&mut out, &mut line);
            }
            Event::Start(Tag::TableCell) => {
                if cell > 0 {
                    line.push_str(" \\(em ");
                }
                cell += 1;
            }
            Event::Start(Tag::Strong) => line.push_str("\\fB"),
            Event::End(TagEnd::Strong) => line.push_str("\\fR"),
            Event::Start(Tag::Emphasis) => line.push_str("\\fI"),
            Event::End(TagEnd::Emphasis) => line.push_str("\\fR"),
            Event::Code(t) => {
                line.push_str("\\fB");
                line.push_str(&roff_escape(&t));
                line.push_str("\\fR");
            }
            Event::Text(t) => line.push_str(&roff_escape(&t).replace('\n', " ")),
            Event::SoftBreak => line.push(' '),
            Event::HardBreak => {
                push_line(&mut out, &mut line);
                out.push_str(".br\n");
            }
            _ => {}
        }
    }
    push_line(&mut out, &mut line);
    out
}

/// Terminal styles.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    pub color: bool,
    pub width: usize,
}

impl Style {
    fn wrap(&self, code: &str, text: &str) -> String {
        if self.color { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_owned() }
    }
}

fn ansi_code(tok: Tok) -> Option<&'static str> {
    Some(match tok {
        Tok::Plain => return None,
        Tok::Keyword => "35",
        Tok::Type => "36",
        Tok::String => "32",
        Tok::Number => "33",
        Tok::Comment => "2",
        Tok::Macro => "34",
        Tok::Attr => "2",
    })
}

/// Fill words to `width` columns after `indent`.
fn fill(text: &str, indent: &str, width: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        let w = visible_len(word);
        if col > 0 && col + 1 + w > width.saturating_sub(indent.len()) {
            out.push('\n');
            col = 0;
        }
        if col == 0 {
            out.push_str(indent);
        } else {
            out.push(' ');
            col += 1;
        }
        out.push_str(word);
        col += w;
    }
    out
}

/// Length without ANSI escapes.
fn visible_len(s: &str) -> usize {
    let mut n = 0;
    let mut esc = false;
    for c in s.chars() {
        if c == '\x1b' {
            esc = true;
        } else if esc {
            if c == 'm' {
                esc = false;
            }
        } else {
            n += 1;
        }
    }
    n
}

/// Markdown to terminal text: wrapped paragraphs, bold headings, highlighted
/// and indented code, bulleted lists, tables as aligned rows.
pub fn to_ansi(md: &str, style: Style) -> String {
    let mut out = String::new();
    let mut line = String::new();
    let mut code: Option<(String, String)> = None;
    let mut list_depth = 0usize;
    let mut table: Vec<Vec<String>> = Vec::new();
    let mut in_table = false;
    let indent = |depth: usize| "  ".repeat(depth);
    for ev in Parser::new_ext(md, options()) {
        match ev {
            Event::End(TagEnd::Heading(_)) => {
                out.push_str(&style.wrap("1;4", line.trim()));
                out.push_str("\n\n");
                line.clear();
            }
            Event::End(TagEnd::Paragraph) => {
                if !in_table {
                    out.push_str(&fill(line.trim(), &indent(list_depth * 2), style.width));
                    out.push_str(if list_depth > 0 { "\n" } else { "\n\n" });
                    line.clear();
                }
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                code = Some((lang, String::new()));
            }
            Event::Text(t) if code.is_some() => code.as_mut().unwrap().1.push_str(&t),
            Event::End(TagEnd::CodeBlock) => {
                let (lang, text) = code.take().unwrap();
                let coil = COIL_TAGS.contains(&lang.as_str());
                let mut rendered = String::new();
                if coil {
                    for (tok, t) in tokens(&text) {
                        match ansi_code(tok).filter(|_| style.color) {
                            Some(c) => rendered.push_str(&format!("\x1b[{c}m{t}\x1b[0m")),
                            None => rendered.push_str(t),
                        }
                    }
                } else {
                    rendered = text;
                }
                for l in rendered.trim_end().lines() {
                    out.push_str("    ");
                    out.push_str(l);
                    out.push('\n');
                }
                out.push('\n');
            }
            Event::Start(Tag::List(_)) => {
                if !line.trim().is_empty() {
                    out.push_str(&fill(line.trim(), &indent(list_depth * 2), style.width));
                    out.push('\n');
                    line.clear();
                }
                list_depth += 1;
            }
            Event::End(TagEnd::List(_)) => {
                list_depth -= 1;
                if list_depth == 0 {
                    out.push('\n');
                }
            }
            Event::Start(Tag::Item) => line.push_str("• "),
            Event::End(TagEnd::Item) => {
                if !line.trim().is_empty() {
                    out.push_str(&fill(line.trim(), &indent((list_depth - 1) * 2 + 1), style.width));
                    out.push('\n');
                }
                line.clear();
            }
            Event::Start(Tag::Table(_)) => {
                in_table = true;
                table.clear();
            }
            Event::Start(Tag::TableHead) | Event::Start(Tag::TableRow) => table.push(Vec::new()),
            Event::End(TagEnd::TableCell) => {
                if let Some(row) = table.last_mut() {
                    row.push(line.trim().to_owned());
                }
                line.clear();
            }
            Event::End(TagEnd::Table) => {
                in_table = false;
                let cols = table.iter().map(Vec::len).max().unwrap_or(0);
                let mut widths = vec![0; cols];
                for row in &table {
                    for (i, c) in row.iter().enumerate() {
                        widths[i] = widths[i].max(visible_len(c));
                    }
                }
                for (r, row) in table.iter().enumerate() {
                    let mut l = String::from("  ");
                    for (i, c) in row.iter().enumerate() {
                        let cell = if r == 0 { style.wrap("1", c) } else { c.clone() };
                        l.push_str(&cell);
                        if i + 1 < row.len() {
                            l.push_str(&" ".repeat(widths[i] - visible_len(c) + 2));
                        }
                    }
                    out.push_str(l.trim_end());
                    out.push('\n');
                }
                out.push('\n');
            }
            Event::Start(Tag::Strong) => line.push_str(if style.color { "\x1b[1m" } else { "" }),
            Event::End(TagEnd::Strong) | Event::End(TagEnd::Emphasis) => line.push_str(if style.color { "\x1b[0m" } else { "" }),
            Event::Start(Tag::Emphasis) => line.push_str(if style.color { "\x1b[3m" } else { "" }),
            Event::Code(t) => {
                let t = t.replace(' ', "\u{a0}");
                line.push_str(&if style.color { format!("\x1b[36m{t}\x1b[0m") } else { format!("`{t}`") });
            }
            Event::Text(t) => line.push_str(&t.replace('\n', " ")),
            Event::SoftBreak => line.push(' '),
            Event::HardBreak => line.push('\n'),
            Event::Html(h) | Event::InlineHtml(h) => line.push_str(&h),
            _ => {}
        }
    }
    if !line.trim().is_empty() {
        out.push_str(&fill(line.trim(), "", style.width));
        out.push('\n');
    }
    out.replace('\u{a0}', " ").trim_end().to_owned() + "\n"
}

#[cfg(test)]
#[path = "markup.tests.rs"]
mod tests;

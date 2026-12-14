//! One source file to its declarations: names, signatures as written,
//! parameters, clauses and `///` docs, read from the parser's AST.

use parser::Pratt;
use parser::ast::{EnumVariantPayload, Expression, FieldModifier, Output, Visibility};

/// A declaration as written in one file, before the library merges impls
/// into their types and decides what is API.
#[derive(Debug, Clone, Default)]
pub struct RawItem {
    /// fn, macro, class, enum, trait, impl, type, const, static; members:
    /// method, static method, field, variant, associated type.
    pub kind: String,
    pub name: String,
    pub signature: String,
    pub generics: String,
    pub params: Vec<RawParam>,
    pub returns: Option<String>,
    pub clauses: Vec<(String, String)>,
    pub invariants: Vec<String>,
    pub ty: Option<String>,
    pub value: Option<String>,
    pub public: bool,
    pub modifiers: Vec<String>,
    pub attrs: Vec<String>,
    pub derives: Vec<String>,
    /// `///` lines joined.
    pub docs: String,
    /// Plain `//` lines right above the declaration.
    pub comment: String,
    /// 1-based line of the declaration's first token after docs/attributes.
    pub line: usize,
    pub members: Vec<RawItem>,
    /// `impl Trait for T`: the trait as written; `impl T`: none.
    pub trait_name: Option<String>,
    /// `impl` target as written (`P<T>`).
    pub target: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RawParam {
    pub name: String,
    pub ty: String,
    pub rest: bool,
    pub doc: Option<String>,
}

/// A `use` in the file.
#[derive(Debug, Clone)]
pub struct RawUse {
    pub path: Vec<String>,
    pub name: String,
    pub alias: Option<String>,
    pub public: bool,
}

/// Everything `coil doc` reads from one file.
#[derive(Debug, Clone, Default)]
pub struct RawFile {
    pub items: Vec<RawItem>,
    pub uses: Vec<RawUse>,
    /// `//!` lines at the top of the file, joined.
    pub module_docs: String,
}

/// Parse `source` and list its declarations. A file that does not parse
/// gives the error message.
pub fn extract(source: &str) -> Result<RawFile, String> {
    let ast = Pratt::default().parse(source).map_err(|m| m.message().to_string())?;
    let mut file = RawFile { module_docs: parser::doc_examples::module_docs(source), ..RawFile::default() };
    let Expression::Program(items) = ast.1.as_ref() else {
        return Ok(file);
    };
    let cx = Cx { src: source };
    for item in items.iter() {
        cx.top(item, &mut file);
    }
    Ok(file)
}

struct Cx<'s> {
    src: &'s str,
}

/// Collapse runs of whitespace into one space.
pub fn norm(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl<'s> Cx<'s> {
    fn slice(&self, start: usize, end: usize) -> &'s str {
        self.src.get(start..end.min(self.src.len())).unwrap_or("")
    }

    fn text(&self, node: &Output<'_>) -> String {
        norm(&strip_comments(self.slice(node.0.start, node.0.end)))
    }

    fn line_of(&self, at: usize) -> usize {
        self.src.as_bytes()[..at.min(self.src.len())].iter().filter(|b| **b == b'\n').count() + 1
    }

    /// The offset of the declaration's first token: past whitespace, `///`
    /// docs, attributes and comments at the start of `start`.
    fn header_start(&self, mut at: usize, end: usize) -> usize {
        let bytes = self.src.as_bytes();
        let end = end.min(bytes.len());
        loop {
            while at < end && bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            if self.src[at..end].starts_with("//") {
                at = self.src[at..end].find('\n').map_or(end, |n| at + n + 1);
            } else if self.src[at..end].starts_with("/*") {
                at = self.src[at..end].find("*/").map_or(end, |n| at + n + 2);
            } else if self.src[at..end].starts_with("#[") {
                let mut depth = 0;
                let mut j = at + 1;
                while j < end {
                    match bytes[j] {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        b'"' => {
                            j += 1;
                            while j < end && bytes[j] != b'"' {
                                if bytes[j] == b'\\' {
                                    j += 1;
                                }
                                j += 1;
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
                at = (j + 1).min(end);
            } else {
                return at;
            }
        }
    }

    /// Plain `//` lines right above the line holding `at` (no blank line
    /// between), joined.
    fn comment_above(&self, at: usize) -> String {
        let line_start = self.src[..at].rfind('\n').map_or(0, |n| n + 1);
        let mut lines = Vec::new();
        let mut end = line_start;
        while end > 0 {
            let prev_end = end - 1; // the '\n'
            let prev_start = self.src[..prev_end].rfind('\n').map_or(0, |n| n + 1);
            let line = self.src[prev_start..prev_end].trim();
            if line.starts_with("//") && !line.starts_with("///") && !line.starts_with("//!") {
                let rest = &line[2..];
                lines.push(rest.strip_prefix(' ').unwrap_or(rest));
                end = prev_start;
            } else {
                break;
            }
        }
        lines.reverse();
        lines.join("\n").trim().to_owned()
    }

    fn header(&self, span_start: usize, header_end: usize) -> (usize, String) {
        let start = self.header_start(span_start, header_end);
        (start, norm(&strip_comments(self.slice(start, header_end))).trim_end_matches('{').trim_end().to_owned())
    }

    fn top(&self, node: &Output<'_>, file: &mut RawFile) {
        match node.1.as_ref() {
            Expression::Statement(inner) | Expression::Expr(inner) | Expression::ExprStatement(inner) => self.top(inner, file),
            Expression::Use { path, name, alias, public, written } => {
                let (path, name, alias) = match written {
                    Some(w) => (w.0.clone(), w.1.clone(), w.2.clone()),
                    None => (path.clone(), name.clone(), alias.clone()),
                };
                file.uses.push(RawUse { path, name, alias, public: *public });
            }
            Expression::Fragment(parts) => {
                // `const NAME[: T] = value;` is a `Constant` then its value.
                if let Some(first) = parts.first()
                    && let Expression::Constant(name, ty, docs, attrs) = first.1.as_ref()
                {
                    let Expression::Identifier(name) = name.1.as_ref() else { return };
                    let value = parts.get(1).map(|v| self.text(v));
                    let end = parts.get(1).map_or(first.0.end, |v| v.0.end);
                    let (start, text) = self.header(node.0.start.min(first.0.start), end);
                    let ty = ty.as_ref().map(|t| self.text(t));
                    file.items.push(RawItem {
                        kind: "const".into(),
                        attrs: attrs.iter().map(|a| a.name.to_owned()).collect(),
                        name: (*name).to_owned(),
                        signature: format!("{text};"),
                        ty,
                        value,
                        public: true,
                        docs: docs.join("\n").trim().to_owned(),
                        comment: self.comment_above(start),
                        line: self.line_of(start),
                        ..RawItem::default()
                    });
                } else {
                    for part in parts {
                        self.top(part, file);
                    }
                }
            }
            _ => {
                if let Some(item) = self.item(node, None) {
                    file.items.push(item);
                }
            }
        }
    }

    /// One declaration; `container` is the kind of the enclosing class,
    /// enum, trait or impl.
    fn item(&self, node: &Output<'_>, container: Option<&str>) -> Option<RawItem> {
        let span = node.0;
        match node.1.as_ref() {
            Expression::Method(vis, inner) => {
                let mut item = self.item(inner, container)?;
                // The outer span keeps `pub` / `static`.
                let end = match inner.1.as_ref() {
                    Expression::Function { body: Some(body), .. } if body.0.start > inner.0.start => body.0.start,
                    _ => inner.0.end,
                };
                let (start, text) = self.header(span.start, end);
                let text = text.trim_end_matches(';').trim_end().to_owned();
                item.signature = strip_contracts(&text);
                item.modifiers = modifiers_before(&text, "fn");
                item.public = *vis == Visibility::Public;
                item.line = self.line_of(start);
                if item.modifiers.iter().any(|m| m == "static") {
                    item.kind = "static method".into();
                }
                Some(item)
            }
            Expression::Function { docs, attrs, name, is_static, args, returns, where_constraints, effects, contracts, body, .. } => {
                // A trait method without a body has an empty one at its start.
                let end = body.as_ref().filter(|b| b.0.start > span.start).map_or(span.end, |b| b.0.start);
                let (start, text) = self.header(span.start, end);
                let text = text.trim_end_matches(';').trim().to_owned();
                let mut clauses = Vec::new();
                if let Some(e) = effects
                    && !e.pure
                {
                    clauses.push(("uses".to_owned(), format!("{{{}}}", e.uses.join(", "))));
                }
                if !where_constraints.is_empty() {
                    let parts: Vec<String> = where_constraints
                        .iter()
                        .map(|w| {
                            if w.args.is_empty() {
                                w.class.to_owned()
                            } else {
                                format!("{}<{}>", w.class, w.args.iter().map(|a| self.text(a)).collect::<Vec<_>>().join(", "))
                            }
                        })
                        .collect();
                    clauses.push(("where".to_owned(), parts.join(", ")));
                }
                for c in contracts {
                    let clause = norm(&strip_comments(self.slice(c.span.start, c.span.end)));
                    let kw = c.kind.keyword();
                    clauses.push((kw.to_owned(), clause.strip_prefix(kw).unwrap_or(&clause).trim().to_owned()));
                }
                let kind = match container {
                    Some(_) if *is_static => "static method",
                    Some(_) => "method",
                    None => "fn",
                };
                let mods = modifiers_before(&text, "fn");
                Some(RawItem {
                    kind: kind.into(),
                    name: (*name).to_owned(),
                    generics: generics_after(&text, name),
                    signature: strip_contracts(&text),
                    params: self.params(args),
                    returns: returns.as_ref().map(|r| self.text(r)).filter(|r| !r.is_empty()),
                    clauses,
                    public: container.is_none() || mods.iter().any(|m| m == "pub"),
                    modifiers: mods,
                    attrs: attrs.iter().map(|a| a.name.to_owned()).collect(),
                    docs: docs.join("\n").trim().to_owned(),
                    comment: self.comment_above(start),
                    line: self.line_of(start),
                    ..RawItem::default()
                })
            }
            Expression::FnMacroDecl { docs, name, args, returns, body } => {
                let (start, text) = self.header(span.start, body.0.start);
                Some(RawItem {
                    kind: "macro".into(),
                    name: (*name).to_owned(),
                    signature: text,
                    params: self.params(args),
                    returns: returns.as_ref().map(|r| self.text(r)),
                    public: true,
                    docs: docs.join("\n").trim().to_owned(),
                    comment: self.comment_above(start),
                    line: self.line_of(start),
                    ..RawItem::default()
                })
            }
            Expression::Class { docs, attrs, name, fields, invariants, .. } => {
                let brace = self.body_brace(span.start, span.end, fields.first().map(|f| f.0.start));
                let (start, text) = self.header(span.start, brace);
                let signature = match text.find(" invariant ") {
                    Some(i) => text[..i].trim().to_owned(),
                    None => text.clone(),
                };
                let members = fields.iter().filter_map(|f| self.field(f)).collect();
                Some(RawItem {
                    kind: "class".into(),
                    name: (*name).to_owned(),
                    generics: generics_after(&signature, name),
                    modifiers: modifiers_before(&signature, "class"),
                    signature,
                    invariants: invariants.iter().map(|c| norm(c.text)).collect(),
                    public: true,
                    derives: derives(attrs),
                    attrs: attrs.iter().map(|a| a.name.to_owned()).collect(),
                    docs: docs.join("\n").trim().to_owned(),
                    comment: self.comment_above(start),
                    line: self.line_of(start),
                    members,
                    ..RawItem::default()
                })
            }
            Expression::EnumDecl { docs, attrs, name, variants, .. } => {
                let brace = self.body_brace(span.start, span.end, variants.first().map(|v| v.0.start));
                let (start, text) = self.header(span.start, brace);
                let members = variants.iter().filter_map(|v| self.variant(v)).collect();
                Some(RawItem {
                    kind: "enum".into(),
                    name: (*name).to_owned(),
                    generics: generics_after(&text, name),
                    modifiers: modifiers_before(&text, "enum"),
                    signature: text,
                    public: true,
                    derives: derives(attrs),
                    attrs: attrs.iter().map(|a| a.name.to_owned()).collect(),
                    docs: docs.join("\n").trim().to_owned(),
                    comment: self.comment_above(start),
                    line: self.line_of(start),
                    members,
                    ..RawItem::default()
                })
            }
            Expression::TypeClass { docs, name, methods, .. } => {
                let brace = self.body_brace(span.start, span.end, methods.first().map(|m| m.0.start));
                let (start, text) = self.header(span.start, brace);
                let members = methods.iter().filter_map(|m| self.item(m, Some("trait"))).collect();
                Some(RawItem {
                    kind: "trait".into(),
                    name: (*name).to_owned(),
                    generics: generics_after(&text, name),
                    modifiers: modifiers_before(&text, "trait"),
                    signature: text,
                    public: true,
                    docs: docs.join("\n").trim().to_owned(),
                    comment: self.comment_above(start),
                    line: self.line_of(start),
                    members,
                    ..RawItem::default()
                })
            }
            Expression::AssocTypeDecl { name, .. } => {
                let (start, text) = self.header(span.start, span.end);
                Some(RawItem {
                    kind: "associated type".into(),
                    name: (*name).to_owned(),
                    signature: text.trim_end_matches(';').trim().to_owned(),
                    public: true,
                    docs: self.docs_above(start),
                    line: self.line_of(start),
                    ..RawItem::default()
                })
            }
            Expression::Implementation { owner, methods, .. } => {
                let brace = self.body_brace(span.start, span.end, methods.first().map(|m| m.0.start));
                let (start, text) = self.header(span.start, brace);
                let target = text.strip_prefix("impl").unwrap_or(&text).trim().to_owned();
                let members = methods.iter().filter_map(|m| self.item(m, Some("impl"))).collect();
                Some(RawItem {
                    kind: "impl".into(),
                    name: bare(owner).to_owned(),
                    signature: text.clone(),
                    target: Some(target),
                    line: self.line_of(start),
                    members,
                    ..RawItem::default()
                })
            }
            Expression::TypeClassImpl { class, args, methods, .. } => {
                let brace = self.body_brace(span.start, span.end, methods.first().map(|m| m.0.start));
                let (start, text) = self.header(span.start, brace);
                let rest = text.strip_prefix("impl").unwrap_or(&text).trim();
                let (trait_text, target) = match rest.find(" for ") {
                    Some(i) => (rest[..i].trim().to_owned(), rest[i + 5..].trim().to_owned()),
                    None => ((*class).to_owned(), args.first().map(|a| self.text(a)).unwrap_or_default()),
                };
                let members = methods.iter().filter_map(|m| self.item(m, Some("impl"))).collect();
                Some(RawItem {
                    kind: "impl".into(),
                    name: bare(&target).to_owned(),
                    signature: text.clone(),
                    trait_name: Some(trait_text),
                    target: Some(target),
                    line: self.line_of(start),
                    members,
                    ..RawItem::default()
                })
            }
            Expression::TypeAlias { docs, name, ty, .. } => {
                let (start, text) = self.header(span.start, span.end);
                let text = text.trim_end_matches(';').trim().to_owned();
                Some(RawItem {
                    kind: if container == Some("trait") { "associated type".into() } else { "type".into() },
                    name: (*name).to_owned(),
                    generics: generics_after(&text, name),
                    value: Some(self.text(ty)),
                    signature: text,
                    public: true,
                    docs: docs.join("\n").trim().to_owned(),
                    comment: self.comment_above(start),
                    line: self.line_of(start),
                    ..RawItem::default()
                })
            }
            Expression::StaticDecl { docs, attrs, is_const, name, ty, init, .. } => {
                let (start, text) = self.header(span.start, span.end);
                let text = text.trim_end_matches(';').trim().to_owned();
                Some(RawItem {
                    attrs: attrs.iter().map(|a| a.name.to_owned()).collect(),
                    kind: if *is_const { "const".into() } else { "static".into() },
                    name: (*name).to_owned(),
                    signature: text,
                    ty: ty.as_ref().map(|t| self.text(t)),
                    value: Some(self.text(init)),
                    public: true,
                    docs: docs.join("\n").trim().to_owned(),
                    comment: self.comment_above(start),
                    line: self.line_of(start),
                    ..RawItem::default()
                })
            }
            _ => None,
        }
    }

    /// `///` lines right above `at` (for nodes whose AST keeps none).
    fn docs_above(&self, at: usize) -> String {
        let mut lines = Vec::new();
        let mut end = self.src[..at].rfind('\n').map_or(0, |n| n + 1);
        while end > 0 {
            let prev_end = end - 1;
            let prev_start = self.src[..prev_end].rfind('\n').map_or(0, |n| n + 1);
            let line = self.src[prev_start..prev_end].trim();
            if let Some(rest) = line.strip_prefix("///") {
                lines.push(rest.strip_prefix(' ').unwrap_or(rest));
                end = prev_start;
            } else {
                break;
            }
        }
        lines.reverse();
        lines.join("\n").trim().to_owned()
    }

    /// The `{` that opens a declaration's body: the last top-level `{`
    /// before its first member (or the last `{` in the span).
    fn body_brace(&self, start: usize, end: usize, first_member: Option<usize>) -> usize {
        let limit = first_member.unwrap_or(end).min(self.src.len());
        let text = &self.src[start..limit];
        // Skip docs/attrs, then find the first `{` outside <...> / (...).
        let from = self.header_start(start, limit) - start;
        let bytes = text.as_bytes();
        let mut depth = 0i32;
        let mut i = from;
        while i < bytes.len() {
            match bytes[i] {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b'"' => {
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'"' {
                        if bytes[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                }
                b'/' if bytes.get(i + 1) == Some(&b'/') => {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                b'{' if depth == 0 => {
                    // `{` after `:`/`->`/`,`/`<`/`(` is a record type, not the body.
                    let before = text[..i].trim_end();
                    if !(before.ends_with(':') || before.ends_with("->") || before.ends_with(',') || before.ends_with('<') || before.ends_with("uses")) {
                        return start + i;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        limit
    }

    fn params(&self, args: &Output<'_>) -> Vec<RawParam> {
        let list: Vec<&Output<'_>> = match args.1.as_ref() {
            Expression::Fragment(items) => items.iter().collect(),
            _ => vec![args],
        };
        list.into_iter()
            .filter_map(|a| match a.1.as_ref() {
                Expression::Argument { docs, ty, name, is_rest } => Some(RawParam {
                    name: (*name).to_owned(),
                    ty: ty.as_ref().map(|t| self.text(t)).unwrap_or_default(),
                    rest: *is_rest,
                    doc: (!docs.is_empty()).then(|| docs.join("\n").trim().to_owned()),
                }),
                _ => None,
            })
            .collect()
    }

    fn field(&self, node: &Output<'_>) -> Option<RawItem> {
        let Expression::Field { docs, attrs, visibility, modifier, name, ty, .. } = node.1.as_ref() else {
            return None;
        };
        let name = match name.1.as_ref() {
            Expression::Identifier(n) => (*n).to_owned(),
            other => other.to_string(),
        };
        let (start, text) = self.header(node.0.start, node.0.end);
        let mut modifiers = Vec::new();
        if *visibility == Visibility::Public {
            modifiers.push("pub".to_owned());
        }
        match modifier {
            FieldModifier::Const => modifiers.push("const".to_owned()),
            FieldModifier::Static => modifiers.push("static".to_owned()),
            FieldModifier::Instance => {}
        }
        Some(RawItem {
            kind: "field".into(),
            name,
            signature: text.trim_end_matches(',').trim().to_owned(),
            ty: Some(self.text(ty)),
            public: *visibility == Visibility::Public,
            modifiers,
            attrs: attrs.iter().map(|a| a.name.to_owned()).collect(),
            docs: docs.join("\n").trim().to_owned(),
            comment: self.comment_above(start),
            line: self.line_of(start),
            ..RawItem::default()
        })
    }

    fn variant(&self, node: &Output<'_>) -> Option<RawItem> {
        let Expression::EnumVariant { docs, attrs, name, payload, .. } = node.1.as_ref() else {
            return None;
        };
        let (start, text) = self.header(node.0.start, node.0.end);
        let text = text.trim_end_matches(',').trim().to_owned();
        let payload_text = match payload {
            EnumVariantPayload::Unit => None,
            _ => Some(text[name.len()..].trim().to_owned()).filter(|s| !s.is_empty()),
        };
        Some(RawItem {
            kind: "variant".into(),
            name: (*name).to_owned(),
            signature: text,
            value: payload_text,
            public: true,
            attrs: attrs.iter().map(|a| a.name.to_owned()).collect(),
            docs: docs.join("\n").trim().to_owned(),
            comment: self.comment_above(start),
            line: self.line_of(start),
            ..RawItem::default()
        })
    }
}

fn derives(attrs: &[parser::ast::Attribute<'_>]) -> Vec<String> {
    attrs
        .iter()
        .filter(|a| a.name == "derive")
        .flat_map(|a| match &a.args {
            parser::ast::AttrArgs::Idents(ids) => ids.iter().map(|s| (*s).to_owned()).collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// `Vec<T>` -> `Vec`.
pub fn bare(name: &str) -> &str {
    let base = name.split('<').next().unwrap_or(name).trim();
    base.rsplit("::").next().unwrap_or(base)
}

/// Words before `keyword` in a header (`pub static`).
fn modifiers_before(text: &str, keyword: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text.split_whitespace() {
        if word == keyword {
            return out;
        }
        out.push(word.to_owned());
    }
    Vec::new()
}

/// `T: Show, U` from `fn f<T: Show, U>(...)`.
fn generics_after(text: &str, name: &str) -> String {
    let Some(at) = find_word(text, name) else { return String::new() };
    let rest = &text[at + name.len()..];
    if !rest.starts_with('<') {
        return String::new();
    }
    let mut depth = 0;
    for (i, c) in rest.char_indices() {
        match c {
            '<' => depth += 1,
            '>' if !rest[..i].ends_with('-') => {
                depth -= 1;
                if depth == 0 {
                    return norm(&rest[1..i]);
                }
            }
            _ => {}
        }
    }
    String::new()
}

fn find_word(text: &str, word: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = text[from..].find(word) {
        let at = from + i;
        let before_ok = at == 0 || !text[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_');
        let after = &text[at + word.len()..];
        let after_ok = !after.starts_with(|c: char| c.is_alphanumeric() || c == '_');
        if before_ok && after_ok {
            return Some(at);
        }
        from = at + word.len();
    }
    None
}

/// A signature without its `requires` / `ensures` clauses.
pub fn strip_contracts(text: &str) -> String {
    for kw in ["requires", "ensures"] {
        if let Some(at) = find_word(text, kw) {
            return strip_contracts(text[..at].trim());
        }
    }
    text.trim().to_owned()
}

/// `text` without `//` and `/* */` comments (string literals kept).
pub fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            out.push_str(&text[start..i]);
            continue;
        }
        if text[i..].starts_with("//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if text[i..].starts_with("/*") {
            let mut depth = 0;
            while i < bytes.len() {
                if text[i..].starts_with("/*") {
                    depth += 1;
                    i += 2;
                } else if text[i..].starts_with("*/") {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
#[path = "extract.tests.rs"]
mod tests;

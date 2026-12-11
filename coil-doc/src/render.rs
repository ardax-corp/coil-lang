//! The documentation set through a theme's templates into files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use minijinja::value::Value;
use minijinja::{AutoEscape, Environment, Error, ErrorKind, State, UndefinedBehavior};

use crate::config::to_json;
use crate::markup;
use crate::model::{DocSet, Item};
use crate::theme::Theme;

/// What a link or page points at.
#[derive(Debug, Clone)]
struct Target {
    lib: usize,
    /// Output file, relative to the output root, with extension.
    file: String,
    /// `{base_url}/{page}` for absolute links.
    page: String,
    anchor: Option<String>,
    label: String,
    /// The id of the page it is on (itself, or the type of a variant).
    page_id: String,
    /// Indices into the set: (lib, module, item, member).
    at: (usize, usize, Option<usize>, Option<usize>),
}

struct Links {
    targets: HashMap<String, Target>,
    /// (key, base URL, external) per library.
    libs: Vec<(String, String, bool)>,
    absolute: bool,
}

impl Links {
    fn url_from(&self, from_file: &str, id: &str) -> Option<String> {
        let t = self.targets.get(id)?;
        let frag = t.anchor.as_ref().map(|a| format!("#{a}")).unwrap_or_default();
        if self.absolute || self.libs[t.lib].2 {
            let base = &self.libs[t.lib].1;
            let page = t.page.strip_suffix("/index").unwrap_or(&t.page);
            return Some(format!("{base}/{page}{frag}"));
        }
        if t.file == from_file {
            return (!frag.is_empty()).then_some(frag);
        }
        Some(format!("{}{frag}", relative(from_file, &t.file)))
    }
}

/// The path from the directory of file `from` to file `to` (both relative
/// to the same root, `/`-separated).
pub fn relative(from: &str, to: &str) -> String {
    let from_dir: Vec<&str> = from.split('/').collect();
    let from_dir = &from_dir[..from_dir.len() - 1];
    let to_parts: Vec<&str> = to.split('/').collect();
    let mut common = 0;
    while common < from_dir.len() && common < to_parts.len() - 1 && from_dir[common] == to_parts[common] {
        common += 1;
    }
    let mut out = "../".repeat(from_dir.len() - common);
    out.push_str(&to_parts[common..].join("/"));
    out
}

/// Path from a file to the output root (`../../`), empty at the root.
fn root_of(file: &str) -> String {
    "../".repeat(file.matches('/').count())
}

fn fill(pattern: &str, page: &str, qualified: &str, module: &str) -> String {
    pattern.replace("{page}", page).replace("{qualified}", qualified).replace("{module}", module)
}

fn join_out(out: &str, file: &str) -> String {
    if out.is_empty() { file.to_owned() } else { format!("{}/{file}", out.trim_end_matches('/')) }
}

fn display(it: &Item) -> String {
    if it.kind == "macro" { format!("{}!", it.name) } else { it.name.clone() }
}

/// Whether a member gets a page of its own.
pub fn member_has_page(m: &Item) -> bool {
    matches!(m.kind.as_str(), "method" | "static method")
}

fn targets(set: &DocSet, theme: &Theme, member_pages: bool) -> HashMap<String, Target> {
    let ext = &theme.meta.extension;
    let files = &theme.meta.files;
    let mut out = HashMap::new();
    for (li, lib) in set.libraries.iter().enumerate() {
        for (mi, m) in lib.modules.iter().enumerate() {
            let mfile = join_out(&lib.out, &format!("{}.{ext}", fill(&files.module, &m.page, &m.path, &m.path)));
            let mpage = format!("{}/index", m.page);
            if m.has_page {
                out.insert(
                    format!("{}/{}", lib.key, m.path),
                    Target { lib: li, file: mfile.clone(), page: mpage, anchor: None, label: m.path.clone(), page_id: format!("{}/{}", lib.key, m.path), at: (li, mi, None, None) },
                );
            }
            for (ii, it) in m.items.iter().enumerate() {
                let q = format!("{}::{}", m.path, it.name);
                let ifile = join_out(&lib.out, &format!("{}.{ext}", fill(&files.item, &it.page, &q, &m.path)));
                let label = if m.auto { display(it) } else { format!("{}::{}", m.path, display(it)) };
                out.insert(
                    it.id.clone(),
                    Target { lib: li, file: ifile.clone(), page: it.page.clone(), anchor: None, label, page_id: it.id.clone(), at: (li, mi, Some(ii), None) },
                );
                for (ki, mem) in it.members.iter().enumerate() {
                    let own = member_pages && member_has_page(mem);
                    let (file, page, anchor) = if own {
                        let mq = format!("{q}::{}", mem.name);
                        (join_out(&lib.out, &format!("{}.{ext}", fill(&files.member, &mem.page, &mq, &m.path))), mem.page.clone(), None)
                    } else {
                        let a = mem.anchor.clone().or_else(|| Some(format!("{}-{}", mem.kind.replace(' ', "-"), mem.name.to_lowercase())));
                        (ifile.clone(), it.page.clone(), a)
                    };
                    out.insert(
                        mem.id.clone(),
                        Target {
                            lib: li,
                            file,
                            page,
                            label: format!("{}::{}", it.name, mem.name),
                            page_id: if anchor.is_some() { it.id.clone() } else { mem.id.clone() },
                            anchor,
                            at: (li, mi, Some(ii), Some(ki)),
                        },
                    );
                }
            }
        }
    }
    out
}

/// Where names in an item's or module's docs resolve.
struct Scope {
    lib: String,
    module: String,
    ty: Option<String>,
    params: std::collections::HashSet<String>,
}

fn scopes(set: &DocSet) -> HashMap<String, Scope> {
    let mut out = HashMap::new();
    for lib in &set.libraries {
        for m in &lib.modules {
            let scope = |ty: Option<String>, it: Option<&Item>| Scope {
                lib: lib.key.clone(),
                module: m.path.clone(),
                ty,
                params: it.map(|i| i.params.iter().map(|p| p.name.clone()).collect()).unwrap_or_default(),
            };
            out.insert(format!("{}/{}", lib.key, m.path), scope(None, None));
            for it in &m.items {
                let ty = matches!(it.kind.as_str(), "class" | "enum" | "trait" | "type" | "primitive").then(|| it.name.clone());
                out.insert(it.id.clone(), scope(ty, Some(it)));
                for mem in &it.members {
                    out.insert(mem.id.clone(), scope(Some(it.name.clone()), Some(mem)));
                }
            }
        }
    }
    out
}

/// Options for one run.
pub struct RenderOptions {
    pub out: PathBuf,
    pub vars: serde_json::Map<String, serde_json::Value>,
    /// Extra stylesheets, copied next to the theme's.
    pub css: Vec<PathBuf>,
    pub title: Option<String>,
}

/// One output page.
#[derive(Debug, Clone)]
pub struct PageRef {
    pub template: &'static str,
    pub file: String,
    /// Position among its siblings: a module among the library's modules
    /// with pages, an item in its module, a method among its type's
    /// methods (associated functions first).
    pub order: usize,
    pub at: (usize, usize, Option<usize>, Option<usize>),
}

/// Everything rendering needs: the environment with the set loaded.
pub struct Renderer {
    env: Environment<'static>,
    set: Value,
    links: Arc<Links>,
    theme: Theme,
    globals: Vec<(&'static str, Value)>,
}

fn err(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidOperation, msg.into())
}

fn current_file(state: &State) -> String {
    state.lookup("file").and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

impl Renderer {
    pub fn new(set: &DocSet, theme: Theme, opts: &RenderOptions) -> Result<Renderer, String> {
        let member_pages = theme.has("member.j2");
        let links = Arc::new(Links {
            targets: targets(set, &theme, member_pages),
            libs: set.libraries.iter().map(|l| (l.key.clone(), l.base_url.trim_end_matches('/').to_owned(), l.external)).collect(),
            absolute: theme.meta.links == "absolute",
        });
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::Chainable);
        env.set_trim_blocks(true);
        env.set_lstrip_blocks(true);
        env.set_keep_trailing_newline(true);
        let html = theme.meta.format == "html";
        env.set_auto_escape_callback(move |_| if html { AutoEscape::Html } else { AutoEscape::None });
        let loader_theme = theme.clone();
        env.set_loader(move |name| Ok(loader_theme.template(name)));

        let value = Value::from_serialize(set);
        let format = theme.meta.format.clone();

        // `x | docs`: doc Markdown for this theme's format, links resolved.
        let l = links.clone();
        let fmt = format.clone();
        env.add_filter("docs", move |state: &State, md: String| -> Result<Value, Error> {
            let from = current_file(state);
            let prepared = markup::prepare(&md, &mut |id| l.url_from(&from, id));
            Ok(match fmt.as_str() {
                "html" => Value::from_safe_string(markup::to_html(&prepared)),
                "man" => Value::from(markup::to_roff(&prepared)),
                _ => Value::from(prepared),
            })
        });
        // `x | inline`: one line of doc Markdown (a summary), no paragraph.
        let l = links.clone();
        let fmt = format.clone();
        env.add_filter("inline", move |state: &State, md: String| -> Result<Value, Error> {
            let from = current_file(state);
            let prepared = markup::prepare(&md, &mut |id| l.url_from(&from, id));
            Ok(match fmt.as_str() {
                "html" => {
                    let h = markup::to_html(&prepared);
                    let h = h.trim();
                    let h = h.strip_prefix("<p>").and_then(|h| h.strip_suffix("</p>")).unwrap_or(h);
                    Value::from_safe_string(h.to_owned())
                }
                "man" => Value::from(markup::to_roff(&prepared).lines().filter(|l| *l != ".PP").collect::<Vec<_>>().join("\n")),
                _ => Value::from(prepared.replace('\n', " ")),
            })
        });
        // `x | link_in(id)`: link inline code in raw doc Markdown as if it
        // were written in the docs of module or item `id` (its scope: the
        // module, the type, the item's parameters stay unlinked).
        let resolver = Arc::new(crate::assemble::Resolver::from_set(set));
        let scopes = Arc::new(scopes(set));
        // `link_in(id, params_of)` takes the parameter names of `params_of`.
        env.add_filter("link_in", move |md: String, id: String, params_of: Option<String>| -> Result<String, Error> {
            let Some(sc) = scopes.get(&id) else { return Err(err(format!("link_in: no item or module `{id}`"))) };
            let params = match &params_of {
                Some(p) => scopes.get(p).map(|s| s.params.clone()).unwrap_or_default(),
                None => sc.params.clone(),
            };
            let cx = crate::assemble::Ctx { lib: &sc.lib, module: &sc.module, ty: sc.ty.as_deref(), this: &id, params };
            Ok(crate::docs::link(&md, &mut |c| resolver.resolve(c, &cx)).0)
        });
        // `mentions(texts)`: ids linked from linked doc Markdown, in order,
        // each once.
        env.add_function("mentions", |texts: Vec<String>| -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            for t in texts {
                let mut rest = t.as_str();
                while let Some(at) = rest.find("](item:") {
                    let tail = &rest[at + 7..];
                    let end = tail.find(')').unwrap_or(tail.len());
                    let id = tail[..end].to_owned();
                    if !out.contains(&id) {
                        out.push(id);
                    }
                    rest = &tail[end..];
                }
            }
            out
        });
        env.add_filter("markdown", |md: String| Value::from_safe_string(markup::to_html(&md)));
        env.add_filter("roff", |text: String| markup::to_roff(&text));
        env.add_filter("plain", |md: String| markup::plain(&md));
        // Runs of whitespace (newlines too) as one space, trimmed.
        env.add_filter("squash", |s: String| s.split_whitespace().collect::<Vec<_>>().join(" "));
        env.add_filter("unlink", |md: String| markup::unlink(&md));
        env.add_filter("first_sentence", |s: String| markup::first_sentence(&s));
        env.add_filter("highlight", |code: String| Value::from_safe_string(markup::highlight(&code)));
        env.add_filter("split", |s: String, sep: String| -> Vec<String> { s.split(sep.as_str()).map(str::to_owned).collect() });
        env.add_filter("anchor", |s: String| markup::anchor(&s));
        // A Markdown table cell: `|` escaped, one line.
        env.add_filter("cell", |s: String| s.replace('|', "\\|").replace('\n', " "));
        // JSON text (YAML accepts it as a scalar), no HTML escaping.
        env.add_filter("json", |v: Value| serde_json::to_string(&v).map_err(|e| err(e.to_string())));
        // A roff-safe single line.
        env.add_filter("roff_text", |s: String| s.replace('\\', "\\e").replace('-', "\\-"));

        // `url(id)`: link to an item or module from this page.
        let l = links.clone();
        env.add_function("url", move |state: &State, id: String| -> Result<Value, Error> {
            Ok(l.url_from(&current_file(state), &id).map(Value::from).unwrap_or(Value::UNDEFINED))
        });
        // `label(id)`: how see-also lists name a page (undefined for a
        // variant or field: use `page_of(id)` first).
        let l = links.clone();
        env.add_function("label", move |id: String| -> Value {
            l.targets.get(&id).filter(|t| t.anchor.is_none()).map(|t| Value::from(t.label.clone())).unwrap_or(Value::UNDEFINED)
        });
        // `page_of(id)`: the id of the page an item is shown on.
        let l = links.clone();
        env.add_function("page_of", move |id: String| -> Value { l.targets.get(&id).map(|t| Value::from(t.page_id.clone())).unwrap_or(Value::UNDEFINED) });
        // `lookup(id)`: the item, member or module with that id.
        let l = links.clone();
        let v = value.clone();
        env.add_function("lookup", move |id: String| -> Result<Value, Error> {
            let Some(t) = l.targets.get(&id) else { return Ok(Value::UNDEFINED) };
            at(&v, t.at)
        });
        // `asset(path)`: a file under the output root, from this page.
        env.add_function("asset", |state: &State, path: String| -> String { format!("{}{path}", root_of(&current_file(state))) });

        let mut vars = serde_json::Map::new();
        for (k, v) in &theme.meta.vars {
            vars.insert(k.clone(), to_json(v));
        }
        vars.extend(opts.vars.clone());
        let mut css = Vec::new();
        for (i, c) in opts.css.iter().enumerate() {
            let name = c.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| format!("extra-{i}.css"));
            css.push(format!("static/extra/{name}"));
        }
        let globals = vec![
            ("vars", Value::from_serialize(&vars)),
            ("css", Value::from_serialize(&css)),
            ("title", Value::from(opts.title.clone().unwrap_or_else(|| set.libraries.first().map(|l| l.name.clone()).unwrap_or_default()))),
            ("format", Value::from(format)),
        ];
        Ok(Renderer { env, set: value, links, theme, globals })
    }

    /// Every page this theme writes for the set.
    pub fn pages(&self, set: &DocSet) -> Vec<PageRef> {
        let mut out = Vec::new();
        if self.theme.has("index.j2") {
            out.push(PageRef {
                template: "index.j2",
                file: format!("{}.{}", self.theme.meta.files.index, self.theme.meta.extension),
                order: 0,
                at: (0, 0, None, None),
            });
        }
        let member_pages = self.theme.has("member.j2");
        for (li, lib) in set.libraries.iter().enumerate() {
            if lib.external {
                continue;
            }
            let mut module_order = 0;
            for (mi, m) in lib.modules.iter().enumerate() {
                if !m.has_page {
                    continue;
                }
                let t = &self.links.targets[&format!("{}/{}", lib.key, m.path)];
                out.push(PageRef { template: "module.j2", file: t.file.clone(), order: module_order, at: (li, mi, None, None) });
                module_order += 1;
                for (ii, it) in m.items.iter().enumerate() {
                    out.push(PageRef { template: "item.j2", file: self.links.targets[&it.id].file.clone(), order: ii, at: (li, mi, Some(ii), None) });
                    if !member_pages {
                        continue;
                    }
                    let mut n = 0;
                    for kind in ["static method", "method"] {
                        for (ki, mem) in it.members.iter().enumerate() {
                            if mem.kind == kind {
                                let file = self.links.targets[&mem.id].file.clone();
                                out.push(PageRef { template: "member.j2", file, order: n, at: (li, mi, Some(ii), Some(ki)) });
                                n += 1;
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// The page for an item or module id.
    pub fn page_of(&self, set: &DocSet, id: &str) -> Option<PageRef> {
        let t = self.links.targets.get(id)?;
        self.pages(set).into_iter().find(|p| p.at == t.at || (p.file == t.file && p.at.3.is_none()))
    }

    /// Render one page.
    pub fn render(&self, page: &PageRef) -> Result<String, String> {
        let tmpl = self.env.get_template(page.template).map_err(describe)?;
        let (li, mi, ii, ki) = page.at;
        let libs = self.set.get_attr("libraries").map_err(describe)?;
        let library = libs.get_item(&Value::from(li)).map_err(describe)?;
        let module = library.get_attr("modules").and_then(|m| m.get_item(&Value::from(mi))).map_err(describe)?;
        let item = match ii {
            Some(i) => module.get_attr("items").and_then(|m| m.get_item(&Value::from(i))).map_err(describe)?,
            None => Value::UNDEFINED,
        };
        let member = match ki {
            Some(k) => item.get_attr("members").and_then(|m| m.get_item(&Value::from(k))).map_err(describe)?,
            None => Value::UNDEFINED,
        };
        let mut ctx: Vec<(&str, Value)> = self.globals.clone();
        ctx.extend([
            ("docset", self.set.clone()),
            ("library", if page.template == "index.j2" { Value::UNDEFINED } else { library }),
            ("module", if page.template == "index.j2" { Value::UNDEFINED } else { module }),
            ("item", item),
            ("member", member),
            ("file", Value::from(page.file.clone())),
            ("root", Value::from(root_of(&page.file))),
            ("page_kind", Value::from(page.template.trim_end_matches(".j2"))),
            ("order", Value::from(page.order)),
        ]);
        let ctx: std::collections::BTreeMap<&str, Value> = ctx.into_iter().collect();
        let text = tmpl.render(Value::from_serialize(&ctx)).map_err(describe)?;
        Ok(tidy(&self.theme.meta.format, &text))
    }

    /// Render an extra template (`theme.toml` `[[extra]]`).
    fn render_extra(&self, template: &str, file: &str) -> Result<String, String> {
        let tmpl = self.env.get_template(template).map_err(describe)?;
        let mut ctx: std::collections::BTreeMap<&str, Value> = self.globals.iter().cloned().collect();
        ctx.insert("docset", self.set.clone());
        ctx.insert("file", Value::from(file.to_owned()));
        ctx.insert("root", Value::from(root_of(file)));
        tmpl.render(Value::from_serialize(&ctx)).map_err(describe)
    }

    /// Write every page, the theme's static files, extra stylesheets, the
    /// search index and the theme's extra files. Returns the files written.
    pub fn write_all(&self, set: &DocSet, opts: &RenderOptions) -> Result<Vec<PathBuf>, String> {
        let mut written = Vec::new();
        let mut seen: HashMap<String, String> = HashMap::new();
        for page in self.pages(set) {
            let label = format!("{:?}", page.at);
            if let Some(prev) = seen.insert(page.file.clone(), label) {
                return Err(format!("two pages write {} ({prev})", page.file));
            }
            let text = self.render(&page).map_err(|e| format!("{}: {e}", page.file))?;
            written.push(write(&opts.out, &page.file, text.as_bytes())?);
        }
        let mut statics = self.theme.statics();
        for (i, c) in opts.css.iter().enumerate() {
            let bytes = std::fs::read(c).map_err(|e| format!("{}: {e}", c.display()))?;
            let name = c.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| format!("extra-{i}.css"));
            statics.push((format!("extra/{name}"), bytes));
        }
        for (rel, bytes) in statics {
            written.push(write(&opts.out, &format!("static/{rel}"), &bytes)?);
        }
        if self.theme.meta.search {
            let index = search_index(set, &self.links);
            let js = format!("window.COIL_DOC_INDEX = {};\n", serde_json::to_string(&index).map_err(|e| e.to_string())?);
            written.push(write(&opts.out, "static/search-index.js", js.as_bytes())?);
        }
        for extra in &self.theme.meta.extra {
            let text = self.render_extra(&extra.template, &extra.output)?;
            written.push(write(&opts.out, &extra.output, text.as_bytes())?);
        }
        Ok(written)
    }
}

/// Markdown: runs of blank lines become one, trimmed, one final newline.
/// man: no blank lines (roff reads them as space).
fn tidy(format: &str, text: &str) -> String {
    match format {
        "markdown" => {
            let mut out = String::new();
            let mut blank = 0;
            for line in text.trim().lines() {
                let line = line.trim_end();
                if line.is_empty() {
                    blank += 1;
                    continue;
                }
                if blank > 0 && !out.is_empty() {
                    out.push('\n');
                }
                blank = 0;
                out.push_str(line);
                out.push('\n');
            }
            out
        }
        "man" => {
            let mut out = String::new();
            let mut example = false;
            for line in text.lines() {
                match line.trim() {
                    ".EX" => example = true,
                    ".EE" => example = false,
                    "" if !example => continue,
                    _ => {}
                }
                out.push_str(line);
                out.push('\n');
            }
            out
        }
        _ => text.to_owned(),
    }
}

/// The set's item at `(lib, module, item, member)`.
fn at(set: &Value, (li, mi, ii, ki): (usize, usize, Option<usize>, Option<usize>)) -> Result<Value, Error> {
    let m = set.get_attr("libraries")?.get_item(&Value::from(li))?.get_attr("modules")?.get_item(&Value::from(mi))?;
    let Some(i) = ii else { return Ok(m) };
    let it = m.get_attr("items")?.get_item(&Value::from(i))?;
    let Some(k) = ki else { return Ok(it) };
    it.get_attr("members")?.get_item(&Value::from(k))
}

fn describe(e: Error) -> String {
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(&e);
    while let Some(s) = src {
        msg.push_str(&format!("\n  caused by: {s}"));
        src = s.source();
    }
    msg
}

fn write(out: &Path, rel: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    let path = out.join(rel);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// Entries for the HTML search box: label, URL from the root, kind, summary.
fn search_index(set: &DocSet, links: &Links) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for lib in &set.libraries {
        for m in &lib.modules {
            if m.has_page {
                let id = format!("{}/{}", lib.key, m.path);
                if let Some(u) = links.url_from("index.html", &id) {
                    out.push(serde_json::json!({"l": m.path, "u": u, "k": "module", "s": m.description.clone().unwrap_or_default()}));
                }
            }
            for it in &m.items {
                if let (Some(u), Some(t)) = (links.url_from("index.html", &it.id), links.targets.get(&it.id)) {
                    out.push(serde_json::json!({"l": t.label, "u": u, "k": it.kind, "s": markup::plain(&markup::first_sentence(&it.docs.summary))}));
                }
                for mem in &it.members {
                    if matches!(mem.kind.as_str(), "field") {
                        continue;
                    }
                    if let (Some(u), Some(t)) = (links.url_from("index.html", &mem.id), links.targets.get(&mem.id)) {
                        out.push(serde_json::json!({"l": t.label, "u": u, "k": mem.kind, "s": markup::plain(&markup::first_sentence(&mem.docs.summary))}));
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
#[path = "render.tests.rs"]
mod tests;

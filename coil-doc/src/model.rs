//! The documentation model: what `coil doc --format json` writes and what
//! every template sees. Bump [`SCHEMA_VERSION`] when a field changes meaning
//! or goes away; adding a field keeps it.

use serde::Serialize;

/// Version of the model's shape (the JSON output and the template context).
pub const SCHEMA_VERSION: u32 = 1;

/// Everything one run documents.
#[derive(Debug, Clone, Serialize)]
pub struct DocSet {
    pub schema_version: u32,
    /// `coil-doc` version that wrote it.
    pub generator: String,
    pub libraries: Vec<Library>,
}

/// Where a library's modules come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// A compiler virtual module (doc stubs: every item is API).
    Builtin,
    /// Written in Coil and shipped inside the compiler.
    Embedded,
    /// coil-stdlib.
    Stdlib,
    /// A package (coil-json, ...).
    Package,
    /// The project being documented.
    Project,
}

impl Origin {
    pub fn parse(text: &str) -> Option<Origin> {
        Some(match text {
            "builtin" => Origin::Builtin,
            "embedded" => Origin::Embedded,
            "stdlib" => Origin::Stdlib,
            "package" => Origin::Package,
            "project" => Origin::Project,
            _ => return None,
        })
    }
}

/// One library: the language, coil-stdlib, a package or a project.
#[derive(Debug, Clone, Serialize)]
pub struct Library {
    /// Short key (`lang`, `stdlib`, `json`); item ids start with it.
    pub key: String,
    /// Display name.
    pub name: String,
    /// Repository name, when known (`coil-json`).
    pub repo: Option<String>,
    /// Commit the sources were read at, when known.
    pub commit: Option<String>,
    /// Libraries whose items this one's docs may link to, tried in order
    /// after its own.
    pub deps: Vec<String>,
    /// Dependencies this library imports under a prefix: prefix to library
    /// key (`stdlib` for `use stdlib::io::sync`). Its docs reach such a
    /// library only through the prefix.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub prefixes: std::collections::BTreeMap<String, String>,
    pub modules: Vec<Module>,
    /// Output subdirectory of the library's pages (empty: the output root).
    pub out: String,
    /// URL prefix of the library's pages, for themes with absolute links.
    pub base_url: String,
    /// Values from the library's `vars` table in `coil-doc.toml`.
    pub vars: serde_json::Map<String, serde_json::Value>,
    /// Documented elsewhere: its pages are not written, links to it go to
    /// `base_url`.
    pub external: bool,
}

/// One module (`io::fs`).
#[derive(Debug, Clone, Serialize)]
pub struct Module {
    /// `io::fs`.
    pub path: String,
    pub origin: Origin,
    /// In scope without a `use` (the prelude).
    pub auto: bool,
    /// From the module's intro: `title:` frontmatter, else none.
    pub title: Option<String>,
    /// From the module's intro: `description:` frontmatter, else none.
    pub description: Option<String>,
    /// Module docs: `//!` lines, or the intro file's body.
    pub docs: Docs,
    /// Documented items, in source order.
    pub items: Vec<Item>,
    /// `pub use` re-exports: what this module names and where it is declared.
    pub reexports: Vec<Reexport>,
    /// Paths of the direct submodules that have pages.
    pub submodules: Vec<String>,
    /// Whether the module gets a page: it or a module below it has items.
    pub has_page: bool,
    /// Page path within the library, no extension: `io/fs`.
    pub page: String,
}

/// A `pub use a::{x};` in a module.
#[derive(Debug, Clone, Serialize)]
pub struct Reexport {
    /// Name as this module exports it.
    pub name: String,
    /// `a::x`: the path as written.
    pub path: String,
    /// The id of the item it names, when documented.
    pub target: Option<String>,
}

/// A documented item or member.
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    /// `json/json::Json` (library key, `/`, module path, `::`, name); a
    /// member adds `::member` to its type's id.
    pub id: String,
    /// fn, macro, class, enum, trait, type, const, static, primitive,
    /// keyword; members: method, static method, field, variant,
    /// associated type.
    pub kind: String,
    pub name: String,
    /// Module path.
    pub module: String,
    /// Owning type name, for members.
    pub parent: Option<String>,
    /// Declaration as written, without docs, attributes, body or contracts.
    pub signature: String,
    /// Generic parameters as written between `<` and `>`.
    pub generics: String,
    pub params: Vec<Param>,
    /// Return type as written; none for `unit` or no `->`.
    pub returns: Option<String>,
    /// `uses`, `where`, `requires`, `ensures` clauses.
    pub clauses: Vec<Clause>,
    /// Class `invariant` expressions.
    pub invariants: Vec<String>,
    /// Field and const types.
    #[serde(rename = "type")]
    pub ty: Option<String>,
    /// Type alias definition, const value, variant payload.
    pub value: Option<String>,
    /// `pub` (members) or always (top-level items).
    pub public: bool,
    /// Modifiers written before the keyword (`pub`, `static`, `pure`, ...).
    pub modifiers: Vec<String>,
    /// `#[derive(...)]` traits.
    pub derives: Vec<String>,
    /// From a doc stub: every member is API.
    pub stub: bool,
    pub source: Source,
    pub docs: Docs,
    /// Every signature, when the name is declared more than once
    /// (`assert!` with and without a message).
    pub overloads: Vec<Overload>,
    /// Fields, variants, methods, associated functions and types.
    pub members: Vec<Item>,
    /// Trait implementations of a type (`impl Show for Point`, derives).
    pub trait_impls: Vec<TraitImpl>,
    /// Types that implement a trait (ids or plain names).
    pub implementors: Vec<Implementor>,
    /// `use module::{Name};`, none for auto-imported modules and members.
    pub import: Option<String>,
    /// Page path within the library, no extension (`io/fs/File`,
    /// `io/fs/File/read`); a variant, field or associated type has its
    /// type's page and an [`Item::anchor`].
    pub page: String,
    /// Fragment on [`Item::page`] (`variant-some`), when the item has no
    /// page of its own.
    pub anchor: Option<String>,
}

/// One more declaration of an overloaded name.
#[derive(Debug, Clone, Serialize)]
pub struct Overload {
    pub signature: String,
    pub params: Vec<Param>,
    pub returns: Option<String>,
    pub clauses: Vec<Clause>,
    pub docs: Docs,
    pub source: Source,
}

#[derive(Debug, Clone, Serialize)]
pub struct Param {
    pub name: String,
    /// Type as written (without `...`).
    #[serde(rename = "type")]
    pub ty: String,
    /// `T... name`.
    pub rest: bool,
    /// The parameter's own `///` lines.
    pub doc: Option<String>,
    /// [`Param::doc`] with links resolved (`item:` targets).
    pub doc_linked: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Clause {
    /// uses, where, requires, ensures.
    pub kind: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TraitImpl {
    /// Trait as written (`Into<string>`).
    #[serde(rename = "trait")]
    pub trait_name: String,
    /// The trait's id, when documented.
    pub trait_id: Option<String>,
    /// Implementing type as written (`Point`).
    pub target: String,
    /// Written as `#[derive(...)]`.
    pub derived: bool,
    pub source: Option<Source>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Implementor {
    /// Type as written.
    pub name: String,
    pub id: Option<String>,
}

/// Where an item is declared.
#[derive(Debug, Clone, Serialize, Default)]
pub struct Source {
    /// Path relative to its library's root (`src/json.coil`).
    pub file: String,
    pub line: usize,
    /// Link to the line, from the library's source URL template.
    pub url: Option<String>,
}

/// Docs split rustdoc style. Every Markdown field has a `*_linked`
/// twin where inline `code` that names an item is a link to `item:<id>`;
/// each renderer turns `item:` links into its own URLs.
#[derive(Debug, Clone, Serialize, Default)]
pub struct Docs {
    /// The `///` text as written.
    pub raw: String,
    /// [`Docs::raw`] with links resolved.
    pub linked: String,
    /// First paragraph, on one line.
    pub summary: String,
    pub summary_linked: String,
    /// Everything after the summary up to the first `# Section`.
    pub body: String,
    pub body_linked: String,
    /// `# Heading` sections, in order.
    pub sections: Vec<Section>,
    /// Code examples in any section.
    pub examples: Vec<Example>,
    /// Ids of the items the docs link to, in order of appearance.
    pub mentions: Vec<String>,
}

impl Docs {
    pub fn section(&self, title: &str) -> Option<&Section> {
        self.sections.iter().find(|s| s.title == title)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Section {
    pub title: String,
    pub markdown: String,
    pub linked: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Example {
    /// run, no_run, should_panic, compile_fail, ignore.
    pub mode: String,
    /// The lines a reader sees (hidden `# ` lines left out).
    pub code: String,
    /// The program a doc-test compiles.
    pub program: String,
}

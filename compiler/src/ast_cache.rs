//! Per-file parsed (then expanded) AST cache.
//!
//! Discover and compile used to parse every file twice. The pipeline now keeps
//! the expanded AST for the rest of the session so `parse → expand → check`
//! is one function for both compile and `typecheck_project`.

use std::collections::HashMap;
use std::pin::Pin;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use parser::{Pratt, ast::Output};
use reporting::Message;

use crate::attrs::{ExpandResult, expand_source_in};
use crate::target_gate::TargetFacts;
use crate::macros::{MacroDecl, PendingMacro};

/// Source plus expanded AST for one file. `ast` borrows pinned `source` (and
/// `'static` strings leaked by attr expand). Field order drops `ast` first.
pub struct CachedAst {
    ast: Option<Output<'static>>,
    /// The file's `... xs` templates, for importers' copies (#1386).
    variadic_templates: Vec<crate::variadic::ForeignTemplate<'static>>,
    /// Macro output parsed into `ast`, its spans moved past the end of
    /// `source` (and of earlier snippets). Dropped after `ast`.
    generated: Vec<Pin<Box<str>>>,
    /// `"\n" + snippet` for each generated snippet, in order.
    generated_text: String,
    /// Path spellings the re-export pass wrote into `ast` (#2899). Dropped
    /// after `ast`.
    renamed_paths: RenamedPaths,
    macro_decls: Vec<MacroDecl>,
    expand: ExpandResult,
    parse_error: Option<Message>,
    expanded: bool,
    checked: bool,
    /// Trait method clauses were copied into this file's impls.
    contracts_inherited: bool,
    /// The target facts `comptime if` decided for, and the names the file
    /// calls `target` functions by: macro output is gated with them too.
    target: Option<(TargetFacts, crate::target_gate::TargetNames)>,
    /// The file's text: `ast` borrows it (a shared copy, so trees cloned
    /// from a [`ParsedSource`] borrow the same text).
    source: Arc<str>,
}

/// A file's text and its tree as parsed, before any pass changed it.
pub struct ParsedSource {
    /// Borrows `source`. Declared first, so it is dropped first.
    ast: Result<Output<'static>, Message>,
    source: Arc<str>,
}

/// Parses kept across typechecks, per file, for a caller that checks the
/// same files again and again (the editor). A file is parsed again only
/// when its text changed.
#[derive(Clone, Default)]
pub struct ParseMemo(Arc<Mutex<HashMap<PathBuf, Arc<ParsedSource>>>>);

impl ParseMemo {
    /// `file`'s tree for `source`, parsed now unless it was parsed before.
    pub fn parse(&self, file: &Path, source: String, facts: &TargetFacts) -> CachedAst {
        let kept = self.lock().get(file).filter(|kept| *kept.source == *source).cloned();
        let parsed = kept.unwrap_or_else(|| {
            let source: Arc<str> = Arc::from(source);
            let ast = Pratt::default().parse(&source);
            // SAFETY: as in `CachedAst::parse`; `ParsedSource` holds `source`.
            let ast = unsafe { extend_parse_lifetime(ast) };
            let parsed = Arc::new(ParsedSource { ast, source });
            self.lock().insert(file.to_path_buf(), parsed.clone());
            parsed
        });
        CachedAst::from_parsed(&parsed, facts)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Arc<ParsedSource>>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl CachedAst {
    /// Parse `source` and decide its `comptime if`s for `facts`.
    pub fn parse(source: String, facts: &TargetFacts) -> Self {
        let source: Arc<str> = Arc::from(source);
        let parsed = Pratt::default().parse(&source);
        // SAFETY: `ast` borrows the shared `source`, whose text never moves
        // and which this struct holds until after `ast` is dropped.
        let parsed = unsafe { extend_parse_lifetime(parsed) };
        Self::from_tree(parsed, source, facts)
    }

    /// [`Self::parse`] of `parsed`'s text, from a copy of its tree.
    pub fn from_parsed(parsed: &ParsedSource, facts: &TargetFacts) -> Self {
        Self::from_tree(parsed.ast.clone(), parsed.source.clone(), facts)
    }

    /// `parsed` borrows `source`.
    fn from_tree(parsed: Result<Output<'static>, Message>, source: Arc<str>, facts: &TargetFacts) -> Self {
        match parsed {
            Ok(mut ast) => {
                let target_names = match crate::target_gate::gate(&mut ast, &source, facts) {
                    Ok(names) => names,
                    Err(gate_error) => return Self::from_tree(Err(gate_error), source, facts),
                };
                crate::const_fold::lift_startup_consts(&mut ast);
                crate::macros::forward_thread_uses(&mut ast);
                Self {
                    ast: Some(ast),
                    variadic_templates: Vec::new(),
                    generated: Vec::new(),
                    generated_text: String::new(),
                    renamed_paths: RenamedPaths::default(),
                    macro_decls: Vec::new(),
                    expand: ExpandResult::default(),
                    parse_error: None,
                    expanded: false,
                    checked: false,
                    contracts_inherited: false,
                    target: Some((facts.clone(), target_names)),
                    source,
                }
            }
            Err(parse_error) => Self {
                ast: None,
                variadic_templates: Vec::new(),
                generated: Vec::new(),
                generated_text: String::new(),
                renamed_paths: RenamedPaths::default(),
                macro_decls: Vec::new(),
                expand: ExpandResult::default(),
                parse_error: Some(parse_error),
                expanded: false,
                checked: false,
                contracts_inherited: false,
                target: None,
                source,
            },
        }
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn parse_error(&self) -> Option<&Message> {
        self.parse_error.as_ref()
    }

    pub fn expanded(&self) -> bool {
        self.expanded
    }

    pub fn checked(&self) -> bool {
        self.checked
    }

    pub fn variadic_templates(&self) -> &[crate::variadic::ForeignTemplate<'static>] {
        &self.variadic_templates
    }

    pub fn set_variadic_templates(&mut self, templates: Vec<crate::variadic::ForeignTemplate<'static>>) {
        self.variadic_templates = templates;
    }

    pub fn mark_checked(&mut self) {
        self.checked = true;
        self.expanded = true;
    }

    pub fn contracts_inherited(&self) -> bool {
        self.contracts_inherited
    }

    pub fn mark_contracts_inherited(&mut self) {
        self.contracts_inherited = true;
    }

    pub fn ast(&self) -> Option<&Output<'static>> {
        self.ast.as_ref()
    }

    /// Keep a literal copied into this tree from another module.
    pub(crate) fn keep_literal(&mut self, value: &str) -> &'static str {
        self.generated.push(Pin::from(Box::<str>::from(value)));
        // SAFETY: like parse_generated, the pinned text outlives the AST.
        unsafe { std::mem::transmute::<&str, &'static str>(self.generated.last().unwrap().as_ref().get_ref()) }
    }

    pub fn ast_mut(&mut self) -> Option<&mut Output<'static>> {
        self.ast.as_mut()
    }

    /// The tree with the store of path spellings rewritten into it.
    pub fn ast_and_renamed_paths_mut(&mut self) -> Option<(&mut Output<'static>, &mut RenamedPaths)> {
        Some((self.ast.as_mut()?, &mut self.renamed_paths))
    }

    /// The renamed-path texts, and the text [`Self::parse_generated`] parsed
    /// last (the strings of the tree it returned point into it).
    pub fn renamed_paths_and_last_generated(&mut self) -> (&mut RenamedPaths, Option<&str>) {
        (&mut self.renamed_paths, self.generated.last().map(|t| &**t))
    }

    /// Expand attributes in place (module path `""`). Idempotent.
    pub fn expand_if_needed(&mut self) -> &ExpandResult {
        self.expand_in("")
    }

    /// Expand attributes in place for a file of module `module`. Idempotent.
    pub fn expand_in(&mut self, module: &str) -> &ExpandResult {
        if !self.expanded
            && let Some(ast) = self.ast.as_mut()
        {
            self.expand = expand_source_in(ast, module);
            self.macro_decls = self.expand.macro_decls.clone();
            self.expanded = true;
        }
        &self.expand
    }

    pub fn take_expand(&mut self) -> ExpandResult {
        self.expand_if_needed();
        std::mem::take(&mut self.expand)
    }

    /// `derive` / macro `attr` items this file declares.
    pub fn macro_decls(&self) -> &[MacroDecl] {
        &self.macro_decls
    }

    /// Register macro items found in generated code: other modules may use
    /// them from the next round on.
    pub fn push_macro_decls(&mut self, decls: impl IntoIterator<Item = MacroDecl>) {
        self.macro_decls.extend(decls);
    }

    /// User macro uses still waiting for the pipeline.
    pub fn pending_macros(&self) -> &[PendingMacro] {
        &self.expand.pending
    }

    /// Queue macro uses found in generated code for the next round.
    pub fn push_pending_macros(&mut self, pending: impl IntoIterator<Item = PendingMacro>) {
        self.expand.pending.extend(pending);
    }

    /// Take the pending user macro uses (the pipeline resolves or reports them).
    pub fn take_pending_macros(&mut self) -> Vec<PendingMacro> {
        std::mem::take(&mut self.expand.pending)
    }

    /// Add diagnostics produced while resolving this file's macros.
    pub fn push_expand_messages(&mut self, messages: impl IntoIterator<Item = Message>) {
        self.expand.messages.extend(messages);
    }

    /// Source plus every generated snippet: what diagnostics are rendered against.
    /// Drop the AST and what only it needs, keeping the text diagnostics
    /// report against: a compile's later stages never read the tree.
    pub fn release_ast(&mut self) {
        self.release_tree();
        self.variadic_templates = Vec::new();
        self.generated = Vec::new();
    }

    /// Drop the tree of a compiled module no later module reads, keeping its
    /// `... xs` templates for importers' copies (and the snippets they
    /// borrow).
    pub fn release_tree(&mut self) {
        self.ast = None;
        self.expand = ExpandResult::default();
    }

    pub fn report_source(&self) -> String {
        if self.generated_text.is_empty() {
            return self.source.to_string();
        }
        format!("{}{}", &*self.source, self.generated_text)
    }

    /// Parse `snippet` (macro output) with spans placed after all earlier
    /// text, so they never collide with the file's own spans and diagnostics
    /// can be rendered against [`Self::report_source`].
    pub fn parse_generated(
        &mut self,
        snippet: &str,
    ) -> Result<(Output<'static>, std::ops::Range<usize>), Message> {
        let offset = self.source.len() + self.generated_text.len() + 1;
        let text: Pin<Box<str>> = Pin::from(Box::<str>::from(snippet));
        self.generated_text.push('\n');
        self.generated_text.push_str(snippet);
        let range = offset..offset + snippet.len();
        // Spans start at `offset`, as if the snippet followed the text so far.
        let parsed = Pratt::default().parse_at(&text, offset);
        // SAFETY: the text is pinned in `generated` for as long as the cache
        // entry lives, and `ast` (which takes these nodes) drops first.
        let mut parsed = parsed.map(|ast| unsafe { extend_ast_lifetime(ast) });
        if let (Ok(ast), Some((facts, names))) = (parsed.as_mut(), self.target.as_ref())
            && let Err(gate_error) = crate::target_gate::gate_generated(ast, &text, facts, names)
        {
            parsed = Err(gate_error);
        }
        self.generated.push(text);
        parsed.map(|ast| (ast, range))
    }
}

/// Owned text for path strings a pass wrote into a cached AST in place of
/// the spelling as written (the re-export pass, #2899), and the way back.
/// The AST borrows the text as `'static`: it lives as long as the cache
/// entry and is never removed, so a node (or a copy of one) never outlives
/// it. One entry per written string and replacement, so it stays as small
/// as the file's paths however often the file is compiled.
#[derive(Default)]
pub struct RenamedPaths {
    /// (written string's address and length, replacement) -> its text.
    texts: std::collections::HashMap<(usize, usize, Box<str>), Pin<Box<str>>>,
    /// A replacement's address -> the string as written.
    written: std::collections::HashMap<usize, &'static str>,
    /// Texts with no spelling to go back to ([`Self::own`]); held so the
    /// AST may borrow them.
    #[allow(dead_code)]
    owned: Vec<Pin<Box<str>>>,
}

impl RenamedPaths {
    /// The text `to` to put in place of `written`, remembering `written`.
    pub fn rename(&mut self, written: &'static str, to: &str) -> &'static str {
        let key = (written.as_ptr() as usize, written.len(), Box::<str>::from(to));
        let text = self.texts.entry(key).or_insert_with(|| Pin::from(Box::<str>::from(to)));
        self.written.insert(text.as_ptr() as usize, written);
        // SAFETY: the text is pinned in `texts`, never removed, and dropped
        // only with the cache entry, after the `ast` that borrows it.
        unsafe { std::mem::transmute::<&str, &'static str>(&**text) }
    }

    /// `to` as text the AST may borrow, that no later run puts back (macro
    /// output named in its provider's view, before it is spliced).
    pub fn own(&mut self, to: &str) -> &'static str {
        let text = Pin::from(Box::<str>::from(to));
        // SAFETY: as in `rename`: pinned, never removed, dropped with the
        // cache entry after the `ast` that borrows it.
        let out = unsafe { std::mem::transmute::<&str, &'static str>(&*text) };
        self.owned.push(text);
        out
    }

    /// The string as written, when `s` is a replacement [`Self::rename`]
    /// gave.
    pub fn written(&self, s: &str) -> Option<&'static str> {
        let w = self.written.get(&(s.as_ptr() as usize))?;
        self.texts
            .get(&(w.as_ptr() as usize, w.len(), Box::<str>::from(s)))
            .is_some_and(|t| std::ptr::eq(t.as_ptr(), s.as_ptr()) && t.len() == s.len())
            .then_some(*w)
    }

    pub fn is_empty(&self) -> bool {
        self.written.is_empty()
    }
}

/// Session cache keyed by normalized path.
#[derive(Default)]
pub struct AstCache {
    files: std::collections::HashMap<PathBuf, CachedAst>,
}

impl AstCache {
    pub fn clear(&mut self) {
        self.files.clear();
    }

    pub fn remove(&mut self, file: &Path) {
        self.files.remove(file);
    }

    pub fn get(&self, file: &Path) -> Option<&CachedAst> {
        self.files.get(file)
    }

    pub fn get_mut(&mut self, file: &Path) -> Option<&mut CachedAst> {
        self.files.get_mut(file)
    }

    pub fn insert(&mut self, file: PathBuf, cached: CachedAst) {
        self.files.insert(file, cached);
    }

    /// [`CachedAst::release_ast`] for every file.
    pub fn release_asts(&mut self) {
        for cached in self.files.values_mut() {
            cached.release_ast();
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&PathBuf, &CachedAst)> {
        self.files.iter()
    }

    pub fn values(&self) -> impl Iterator<Item = &CachedAst> {
        self.files.values()
    }
}

/// SAFETY: caller pins the source `Box<str>` for longer than `ast`.
unsafe fn extend_ast_lifetime(ast: Output<'_>) -> Output<'static> {
    unsafe { std::mem::transmute(ast) }
}

/// SAFETY: caller keeps the parsed text alive and unmoved longer than the tree.
unsafe fn extend_parse_lifetime(parsed: Result<Output<'_>, Message>) -> Result<Output<'static>, Message> {
    unsafe { std::mem::transmute(parsed) }
}

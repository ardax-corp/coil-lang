use std::{
    borrow::Borrow,
    collections::VecDeque,
    io::Write,
    path::{Path, PathBuf},
};

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use common::ProgramDebug;
use parser::{ast::Expression, SimpleSpan};
use reporting::{
    create_sink, Diagnostic, DiagnosticSink, ErrorCode, Message, ReportConfig, SourceId, SourceMap,
};
use crate::host_grants::HostGrants;
use crate::module_roots::{
    default_module_roots,
};
use crate::Compiler;

#[path = "pipeline_macros.rs"]
mod macros;

#[path = "pipeline_contracts.rs"]
mod contracts;

#[path = "pipeline_reexports.rs"]
mod reexports;

#[path = "pipeline_packages.rs"]
mod packages;

#[path = "pipeline_contract_tests.rs"]
mod contract_tests;
pub use contract_tests::CASE_PREFIX as CONTRACT_CASE_PREFIX;

/// Compile failed. Diagnostics are already on the pipeline; the error carries no extra payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompileFail;

/// A queued file to compile, along with the path it was
/// discovered under. The pipeline processes queued files
/// in BFS order from the entry point.
#[derive(Debug)]
struct WorkItem {
    /// Absolute path to the file on disk.
    file: PathBuf,
    /// Module namespace, derived from the file's path
    /// relative to one of the pipeline search roots.
    /// `None` means the file is outside any search root
    /// (we still compile it, but its namespace is the
    /// bare file stem).
    namespace: Option<String>,
}

/// Predicate over a source path (see [`Pipeline::set_keep_fns_in`]).
pub type KeepFnFilter = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// One file, parsed and expanded in `module`.
fn parse_and_expand(
    file: &Path,
    source: String,
    module: &str,
    memo: Option<&crate::ast_cache::ParseMemo>,
    facts: &crate::target_gate::TargetFacts,
) -> crate::ast_cache::CachedAst {
    let mut cached = match memo {
        Some(memo) => memo.parse(file, source, facts),
        None => crate::ast_cache::CachedAst::parse(source, facts),
    };
    let _ = cached.expand_in(module);
    cached
}

/// [`parse_and_expand`] of `jobs` (a file, its source, its module) on several
/// threads, as deep as the main thread: an AST's depth follows its source.
fn parse_all(
    jobs: Vec<(PathBuf, String, String)>,
    memo: Option<&crate::ast_cache::ParseMemo>,
    facts: &crate::target_gate::TargetFacts,
) -> Vec<(PathBuf, crate::ast_cache::CachedAst)> {
    const STACK_BYTES: usize = 8 << 20;
    const MAX_THREADS: usize = 8;
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let threads = jobs.len().min(cores).min(MAX_THREADS);
    let jobs = std::sync::Mutex::new(jobs);
    let next = || jobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pop();
    let work = || {
        let mut done = Vec::new();
        while let Some((file, source, module)) = next() {
            let cached = parse_and_expand(&file, source, &module, memo, facts);
            done.push((file, cached));
        }
        done
    };
    std::thread::scope(|scope| {
        // This thread parses too, so a limit that refuses a thread costs only speed.
        let workers: Vec<_> = (1..threads)
            .filter_map(|_| std::thread::Builder::new().stack_size(STACK_BYTES).spawn_scoped(scope, work).ok())
            .collect();
        let mut parsed = work();
        parsed.extend(workers.into_iter().flat_map(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e))));
        // Threads finish in any order; a compile does not depend on it.
        parsed.sort_by(|(a, _), (b, _)| a.cmp(b));
        parsed
    })
}

/// Where [`Pipeline::compile_src_from_file`] is (see [`Pipeline::set_progress`]).
#[derive(Debug, Clone, Copy)]
pub enum CompileStep<'a> {
    /// Discovery found this many modules to compile.
    Modules(usize),
    /// Compiling this module.
    Module(&'a std::path::Path),
    /// Every module compiled: linking and lowering to code.
    Link,
}

/// A [`Pipeline::set_progress`] callback.
pub type CompileProgress = std::sync::Arc<dyn Fn(CompileStep<'_>) + Send + Sync>;

pub struct Pipeline {
    failed: bool,
    project_root: PathBuf,
    /// `use`/`mod` search roots, relative to [`Self::project_root`] or absolute.
    roots: Vec<PathBuf>,
    /// Dependency packages and their prefixes (`--package`, `--dep`);
    /// `None`: the roots are one namespace.
    packages: Option<std::sync::Arc<crate::packages::Packages>>,
    /// Mistakes in `use` paths [`Self::canonicalize_uses`] found per file,
    /// reported when discovery reaches the file.
    package_errors: HashMap<PathBuf, Vec<Message>>,
    /// Set of files already visited (used to short-circuit
    /// diamond dependencies in the worklist).
    ///
    /// A `Vec<PathBuf>` rather than a `HashSet` because
    /// typical projects have <100 source files and a
    /// linear scan is faster than hashing for that size.
    /// Each entry is checked exactly once per `enqueue_file`
    /// call, and the per-file `PathBuf` allocation dominates
    /// the linear scan cost.
    processed: Vec<PathBuf>,
    /// FIFO queue of files to process. Drained front-to-back.
    worklist: VecDeque<WorkItem>,
    /// `use`/`mod` edges for topo-sort compile order (discovery can reorder worklist).
    module_deps: HashMap<PathBuf, Vec<PathBuf>>,
    /// The span of the first `use` / `mod` of each edge in [`Self::module_deps`]
    /// (`(from, on)`), for an import cycle's diagnostic.
    module_dep_spans: HashMap<(PathBuf, PathBuf), std::ops::Range<usize>>,
    /// Built-in modules the program uses, each with the program's own file
    /// of that name ([`Self::note_hidden_module`]).
    hidden_modules: HashMap<&'static str, Option<PathBuf>>,
    /// The entry file (the file passed to `compile`).
    /// This file is special: it's the program root and
    /// lives in the top-level namespace (no prefix),
    /// regardless of its path on disk. Every other
    /// file gets its path-derived namespace.
    entry_file: Option<PathBuf>,
    /// Parsed-source cache: avoids re-reading files between discovery and compile.
    source_interner: common::Interner<PathBuf>,
    source_cache: Vec<Option<String>>,
    /// Unsaved editor buffers keyed by their normalized path.
    overlays: HashMap<PathBuf, String>,
    /// Parsed + expanded AST per file (discover / compile / typecheck).
    ast_cache: crate::ast_cache::AstCache,
    /// The file each compiled program came from, by its program number
    /// (foreign clones compile from its AST).
    program_files: HashMap<usize, PathBuf>,
    /// When true, harness tests are compiled into the program (see `--include-tests`).
    include_tests: bool,
    /// See [`Self::set_test_wrappers`].
    test_wrappers: bool,
    /// Calls per generated contract test case; 0 generates none.
    contract_runs: u32,
    /// Files other than the entry whose functions would get contract tests.
    contract_sources: Vec<PathBuf>,
    /// Coverage: keep every function defined in files this accepts.
    keep_fns_in: Option<KeepFnFilter>,
    /// When false (`--auto-par off`), skip auto fork-join.
    auto_par: bool,
    par_loop_grain_cap: Option<i64>,
    /// Typed inlining of HIR bodies, when set; `None` keeps the compiler's
    /// [`crate::opt::OptimizeOptions::hir_inline`] (on).
    hir_inline: Option<bool>,
    /// `--early-free on|off`; `None` follows the opt level.
    early_free: Option<bool>,
    /// [`Self::set_deny_warnings`].
    deny_warnings: bool,
    /// `--memory`: the strategy the program's bodies are compiled for.
    memory: common::MemoryStrategy,
    /// Qualified strategy type, independent of the runtime policy it uses.
    registered_strategy: Option<(String, String)>,
    allocator_hooks: crate::strategy::Overrides,
    /// The runtime's hooks the program's strategy replaced.
    strategy_overrides: Vec<&'static str>,
    memory_options: common::MemoryOptions,
    /// `--memory` as given ([`Self::set_memory`]): `#[memory(...)]` on the
    /// entry module's `fn main` may name the same strategy, no other.
    memory_flag: Option<String>,
    /// Host/test `dload` grants (stem + file to hash). Not set from CLI flags.
    extra_dload_grants: Vec<(String, PathBuf)>,
    /// Host/test extra stems with no lock hash (`set_dload_allowlist`).
    extra_dload_stems: Vec<String>,
    /// CLI / Pipeline API grants and dload pins.
    host_grants: HostGrants,
    /// Optimization preset ([`crate::OptLevel`], COI-127 / COI-173): which HIR
    /// and MIR passes run, and the inline budget. Default Standard.
    opt_level: crate::OptLevel,
    /// `--contracts`; `None` derives it from the opt level.
    contracts: Option<crate::ContractLevel>,
    /// `-g0` / `-g1` / `-g2`; `None` derives it from the opt level.
    debug_level: Option<common::DebugLevel>,
    /// [`Self::set_runs_mir`].
    runs_mir: bool,
    /// I7: `coil debug` sets this; B8 does not disable MIR specialize.
    debugger_attached: bool,
    /// Collect HIR and compile-time counters for `--opt-stats` (COI-131).
    collect_opt_stats: bool,
    /// Off: no call is computed at compile time, whatever the level.
    /// `--fold-calls` sets it.
    call_fold: bool,
    /// Built on first use. `coil run` never compiles, and `Compiler::default`
    /// (builtin typeclasses + Vec signatures) was ~28% of process startup.
    compiler: std::cell::OnceCell<Compiler>,
    /// Standard-native name/id pairs from [`common::HOST_NATIVES`], replayed
    /// into the compiler when it is first built.
    pending_native_ids: Vec<(String, usize)>,
    /// Owned diagnostic sink (pretty / SARIF / LSP).
    sink: Box<dyn DiagnosticSink>,
    /// How many diagnostics reached [`Self::sink`] ([`Self::diagnostics_emitted`]).
    diagnostics: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// How many compiler messages have already been emitted to [`Self::sink`].
    messages_emitted: usize,
    /// Told what [`Self::compile_src_from_file`] is doing (a CLI progress bar).
    progress: Option<CompileProgress>,
    /// Runs user macros at compile time (`coil` wires the runtime here).
    macro_host: Option<std::sync::Arc<dyn crate::macros::MacroHost>>,
    /// Files whose macros an enclosing pipeline is expanding (cycle check).
    macro_stack: Vec<PathBuf>,
    /// Compiles a macro expansion program: provider modules keep their
    /// lowered macro functions (other pipelines drop them, see
    /// [`macros::strip_compile_time_items`]).
    expansion_program: bool,
    /// Generated-code spans per file, for moving diagnostics to macro sites.
    generated_ranges: Vec<macros::GeneratedRange>,
    /// Parses kept across sessions (see [`Self::keep_parses`]).
    parse_memo: Option<crate::ast_cache::ParseMemo>,
    /// Items each derived type already received, to splice in derive order.
    derived_items: HashMap<(PathBuf, parser::SimpleSpan), usize>,
}

impl Default for Pipeline {
    fn default() -> Self {
        Self::new()
    }
}

/// `file` relative to `dir` when under it, also when one of the two goes
/// through a link (macOS: `/var` is `/private/var`); else as is.
fn relative_to(file: &Path, dir: &Path) -> PathBuf {
    if let Ok(rel) = file.strip_prefix(dir) {
        return rel.to_path_buf();
    }
    match (file.canonicalize(), dir.canonicalize()) {
        (Ok(f), Ok(d)) => f.strip_prefix(&d).map_or_else(|_| file.to_path_buf(), Path::to_path_buf),
        _ => file.to_path_buf(),
    }
}

impl Pipeline {
    /// Keep each file's parse across typechecks and reuse it while the file's
    /// text is unchanged (an editor checks the same files on every edit).
    pub fn keep_parses(&mut self) {
        self.parse_memo.get_or_insert_with(Default::default);
    }

    /// Override a source file with in-memory text until [`Self::clear_file_text`].
    pub fn set_file_text(&mut self, file: PathBuf, text: String) {
        self.ast_cache.remove(&file);
        self.overlays.insert(file, text);
    }

    /// Remove an in-memory source override.
    pub fn clear_file_text(&mut self, file: &Path) {
        self.ast_cache.remove(file);
        self.overlays.remove(file);
    }

    /// In-memory override for `file`, if the editor (or a test) set one.
    pub fn overlay_text(&self, file: &Path) -> Option<&str> {
        self.overlays.get(file).map(String::as_str)
    }
    /// Record HostInvoke ids from [`common::HOST_NATIVES`] (no runtime closures).
    fn register_standard_host_natives(&mut self) {
        self.pending_native_ids = common::host_native_ids()
            .map(|(name, id)| (name.to_string(), id))
            .collect();
    }

    /// Code entry offset for a registered function (for tests).
    pub fn function_offset(&self, name: &str) -> Option<usize> {
        self.compiler_lazy().function_offset(name)
    }

    pub fn compiler(&self) -> &Compiler {
        self.compiler_lazy()
    }

    /// Build the compiler on first access, replaying the buffered standard
    /// native ids the typechecker needs.
    fn compiler_lazy(&self) -> &Compiler {
        self.compiler.get_or_init(|| {
            let mut c = Compiler::default();
            for (name, id) in &self.pending_native_ids {
                c.register_native_id(name, *id);
            }
            c.set_opt_level(self.opt_level);
            c.set_debugger_attached(self.debugger_attached);
            c.set_auto_par(self.auto_par);
            c.set_par_loop_grain_cap(self.par_loop_grain_cap);
            if let Some(on) = self.hir_inline {
                c.set_hir_inline(on);
            }
            if let Some(on) = self.early_free_setting() {
                c.set_early_free(on);
            }
            c.set_include_tests(self.include_tests);
            c.set_test_wrappers(self.test_wrappers);
            c.set_keep_fns_in(self.keep_fns_in.clone());
            c
        })
    }

    /// Drop the compiler so the next access builds a fresh one. Checker
    /// tables (instances, overloads) are per-session: a second typecheck on
    /// the same compiler re-registers every decl as a duplicate.
    fn reset_compiler(&mut self) {
        self.compiler = std::cell::OnceCell::new();
        self.messages_emitted = 0;
    }

    fn compiler_lazy_mut(&mut self) -> &mut Compiler {
        let _ = self.compiler_lazy();
        self.compiler
            .get_mut()
            .expect("compiler initialized by compiler_lazy")
    }

    /// Borrow the compiler's accumulated diagnostic
    /// messages.
    pub fn messages(&self) -> &[Message] {
        self.compiler_lazy().get_messages()
    }

    /// Typecheck an entry and its discovered modules without generating
    /// code. Each result is associated with the source file that was
    /// checked, which makes this suitable for editor diagnostics.
    ///
    /// Bind roots with [`Self::bind_project_root`].
    pub fn typecheck_project(&mut self, file: &Path) -> Vec<(PathBuf, Vec<Message>)> {
        self.typecheck_project_unless(file, &|| false)
            .expect("a typecheck that is never cancelled finishes")
    }

    /// [`Self::typecheck_project`], abandoned as soon as `cancelled` says so
    /// between modules (an editor drops a check that new edits made stale).
    /// `None` when cancelled; the checker is then incomplete until the next
    /// typecheck.
    pub fn typecheck_project_unless(
        &mut self,
        file: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<Vec<(PathBuf, Vec<Message>)>> {
        self.reset_compiler();
        self.reset_session();
        self.sync_host_caps();
        self.entry_file = Some(file.to_path_buf());
        self.enqueue_file(file.to_path_buf());
        self.discover_all();
        let selection_errors = self.choose_program_memory(file);
        if cancelled() {
            return None;
        }
        self.expand_user_macros();
        if cancelled() {
            return None;
        }

        let mut results = Vec::new();
        // Discovery drops files that fail to parse from the worklist; still
        // report their parse error against the file itself.
        let mut broken = HashSet::default();
        for file in &self.processed {
            if let Some(err) = self.ast_cache.get(file).and_then(|c| c.parse_error()) {
                results.push((file.clone(), vec![err.clone()]));
                broken.insert(file.clone());
            }
        }
        if let Some(cycle) = self.import_cycle() {
            let (file, _, msg) = self.import_cycle_error(&cycle);
            self.compiler_lazy_mut().push_message(msg.clone());
            results.push((file, vec![msg]));
            return Some(results);
        }
        let signal_handlers = self.ast_cache.iter().any(|(path, cached)| {
            crate::macros::embedded_module(path).is_none()
                && cached.ast().is_some_and(crate::typechecking::control_flow::registers_signal_handlers)
        });
        self.compiler_lazy_mut().set_program_signal_handlers(signal_handlers);
        for item in self.worklist_in_dependency_order() {
            if cancelled() {
                return None;
            }
            // Importers of an unparsable module would only report cascades
            // ("non-class type") from its missing decls; wait for the fix.
            let dep_broken = self
                .module_deps
                .get(&item.file)
                .is_some_and(|deps| deps.iter().any(|d| broken.contains(d)));
            if dep_broken {
                broken.insert(item.file.clone());
                results.push((item.file, Vec::new()));
                continue;
            }
            let namespace = if self.entry_file.as_ref() == Some(&item.file) {
                String::new()
            } else {
                item.namespace
                    .or_else(|| {
                        self.module_namespace(&item.file)
                    })
                    .unwrap_or_default()
            };
            let before = self.compiler_lazy_mut().get_messages().len();
            if !self.parse_expand_check_file(&item.file, &namespace, false) {
                let extra = self.compiler_lazy_mut().get_messages()[before..].to_vec();
                results.push((item.file, extra));
                continue;
            }
            let raw = self.compiler_lazy_mut().get_messages()[before..].to_vec();
            let mut messages: Vec<Message> = raw
                .iter()
                .map(|m| self.remap_generated(&item.file, m))
                .collect();
            if let Some(source) = self.ast_cache.get(&item.file).map(|c| c.source().to_string()) {
                crate::allow::drop_allowed(&source, &mut messages);
            }
            results.push((item.file, messages));
        }
        for (path, error) in selection_errors {
            if let Some((_, messages)) = results.iter_mut().find(|(file, _)| *file == path) {
                messages.push(error);
            } else {
                results.push((path, vec![error]));
            }
        }
        Some(results)
    }

    /// Project directory (cwd unless [`Self::bind_project_root`] set another).
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// `use`/`mod` search roots (default `["src"]` relative to the project dir).
    pub fn module_roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Files discovered on the last compile/typecheck (use-graph, not a root walk).
    pub fn discovered_files(&self) -> &[PathBuf] {
        &self.processed
    }

    /// Entry file of the last compile/typecheck.
    pub fn entry_file(&self) -> Option<&Path> {
        self.entry_file.as_deref()
    }

    /// Bind the project directory and `use`/`mod` search roots.
    ///
    /// Empty `roots` means [`default_module_roots`] (`["src"]`).
    /// CLI and tests pass extra `--root` directories here.
    pub fn bind_project_root(&mut self, project_dir: PathBuf, roots: Vec<PathBuf>) {
        let roots = if roots.is_empty() {
            default_module_roots()
        } else {
            roots
        };
        if project_dir == self.project_root && roots == self.roots {
            return;
        }
        self.project_root = project_dir;
        self.roots = roots;
    }

    /// Bind `project_dir` with default `src` plus `extra` roots (test helper).
    pub fn bind_project_roots_with_default(
        &mut self,
        project_dir: PathBuf,
        extra: impl IntoIterator<Item = PathBuf>,
    ) {
        let mut roots = default_module_roots();
        for r in extra {
            if !roots.contains(&r) {
                roots.push(r);
            }
        }
        self.bind_project_root(project_dir, roots);
    }

    /// Extra `use`/`mod` roots for this repo's examples and stdlib checkouts.
    ///
    /// CLI/tests pass these as `--root`. Nothing reads an environment
    /// variable for roots (#1871).
    pub fn workspace_language_extra_roots() -> Vec<PathBuf> {
        let ws = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("compiler crate parent is the workspace");
        let mut extra = vec![ws.join("examples/src"), ws.join(".deps/coil-stdlib/src")];
        if let Some(parent) = ws.parent() {
            extra.push(parent.join("coil-stdlib/src"));
        }
        extra
    }

    /// Workspace `src`, `examples/src`, and coil-stdlib checkouts (test helper).
    pub fn bind_workspace_language_roots(&mut self) {
        let ws = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("compiler crate parent is the workspace");
        self.bind_project_roots_with_default(ws.to_path_buf(), Self::workspace_language_extra_roots());
    }

    /// Grant `dload` of `stem` for the SHA-256 of `path` (host/tests).
    ///
    /// The CLI never calls this. Consumer stems are `--allow-dload` / 
    /// [`Self::grant_dload_allow`] plus `--dload-pin`, or allow plus
    /// `--dload-trusted` (hash skip only).
    /// Host grants do not restore a first-party exemption.
    pub fn grant_dload_file(&mut self, stem: impl Into<String>, path: PathBuf) {
        self.extra_dload_grants.push((stem.into(), path));
        self.try_sync_host_caps();
    }

    /// Host/test extra stem with no lock hash (libc fixtures). Not a consumer grant.
    pub fn grant_dload_stem(&mut self, stem: impl Into<String>) {
        self.extra_dload_stems.push(stem.into());
        self.try_sync_host_caps();
    }

    /// Consumer `dload` stem (`--allow-dload`). Still needs a pin or trusted stem.
    ///
    /// Libc aliases stay denied at the gate even if listed here.
    pub fn grant_dload_allow(&mut self, stem: impl Into<String>) {
        self.host_grants.grant_dload_allow(stem);
        self.try_sync_host_caps();
    }

    /// Allow `env::exit` (`--allow-exit`).
    pub fn grant_exit(&mut self) {
        self.host_grants.allow_exit = true;
        self.try_sync_host_caps();
    }

    /// Allow a capability by name (`read`, `write`, `net`, `env`, `exec`,
    /// `exit`, `ffi-exec`): `--allow-<name>`. False for an
    /// unknown name.
    pub fn grant_capability(&mut self, name: &str) -> bool {
        let known = self.host_grants.grant_named(name);
        self.try_sync_host_caps();
        known
    }

    /// Allow every capability except `dload` (`--allow-all`).
    pub fn grant_all(&mut self) {
        self.host_grants.grant_all();
        self.try_sync_host_caps();
    }

    /// Allow FFI process-exec symbols at typecheck (`--allow-ffi-exec`).
    pub fn grant_ffi_exec(&mut self) {
        self.host_grants.allow_ffi_exec = true;
        self.try_sync_host_caps();
    }

    /// Allow `extern "c"` blocks at typecheck (`--allow-libc`).
    pub fn grant_libc(&mut self) {
        self.host_grants.allow_libc = true;
        self.try_sync_host_caps();
    }

    /// Replace host grants (CLI / embedders).
    pub fn set_host_grants(&mut self, grants: HostGrants) {
        self.host_grants = grants;
        self.try_sync_host_caps();
    }

    fn extra_dload_stems_for_check(&self) -> Vec<String> {
        let mut extra = self.extra_dload_stems.clone();
        for (stem, _) in &self.extra_dload_grants {
            if !extra.iter().any(|s| s == stem) {
                extra.push(stem.clone());
            }
        }
        extra
    }

    fn sync_host_caps(&mut self) {
        let grants = self.host_grants.clone();
        let extra = self.extra_dload_stems_for_check();
        self.compiler_lazy_mut().set_host_grants(grants, extra);
    }

    fn try_sync_host_caps(&mut self) {
        if self.compiler.get().is_some() {
            self.sync_host_caps();
        }
    }

    /// Host grants applied at typecheck (deny-all until set). The runtime does not
    /// re-apply these; the compiled artifact is the grant.
    pub fn host_grants(&self) -> &HostGrants {
        &self.host_grants
    }

    pub fn extra_dload_stems(&self) -> &[String] {
        &self.extra_dload_stems
    }

    pub fn extra_dload_grants(&self) -> &[(String, PathBuf)] {
        &self.extra_dload_grants
    }

    /// `(stem, sha256)` pins from `--dload-pin`.
    pub fn dload_native_pins(&self) -> Vec<(String, String)> {
        self.host_grants.dload_pins.clone()
    }

    /// Each `extern` function's library (as its block names it) and C
    /// symbol, from the last compile.
    pub fn extern_symbols(&self) -> Vec<(String, String)> {
        self.compiler_lazy().extern_symbols().to_vec()
    }

    /// The program's `extern fn`s, in declaration order.
    pub fn exports(&self) -> Vec<common::ExportedFn> {
        self.compiler_lazy().exports().to_vec()
    }

    pub fn dload_trusted_stems(&self) -> Vec<String> {
        self.host_grants.dload_trusted.clone()
    }

    /// Compute C align/pad once for every `extern struct` (declaration
    /// order), with the target's pointer width.
    pub fn archived_struct_layouts(&self) -> Vec<common::CStructLayout> {
        let defs = self.compiler_lazy().c_structs().iter().map(|d| {
            (d.name.clone(), d.fields.clone())
        });
        common::compute_c_struct_layouts_for(defs, self.host_grants.target_ptr_bytes()).unwrap_or_default()
    }

    pub fn ffi_search_path_bufs(&self) -> Vec<std::path::PathBuf> {
        let mut search: Vec<std::path::PathBuf> = Vec::new();
        for p in &self.host_grants.ffi_search_paths {
            let resolved = if p.is_absolute() {
                p.clone()
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(p)
            };
            if !search.iter().any(|s| s == &resolved) {
                search.push(resolved);
            }
        }
        search
    }

    pub fn new() -> Self {
        Self::with_reporter(ReportConfig::default(), Box::new(std::io::stderr()))
    }

    /// Construct a pipeline with an explicit diagnostic sink config and writer.
    ///
    /// Used by the CLI (`--log-json` / `--log-lsp`) and by unit tests that
    /// capture rendered diagnostics into a buffer.
    pub fn with_reporter(config: ReportConfig, writer: Box<dyn Write + Send>) -> Self {
        let cwd = std::env::current_dir().expect("Unable to determine current working directory");
        let diagnostics = std::sync::Arc::default();
        let sink = Box::new(CountedSink {
            inner: create_sink(&config, SourceMap::new(), writer),
            emitted: std::sync::Arc::clone(&diagnostics),
        });

        let mut pipeline = Self {
            failed: false,
            project_root: cwd,
            roots: default_module_roots(),
            packages: crate::packages::cli_packages(),
            package_errors: HashMap::default(),
            processed: Vec::new(),
            worklist: VecDeque::new(),
            module_deps: HashMap::default(),
            module_dep_spans: HashMap::default(),
            hidden_modules: HashMap::default(),
            entry_file: None,
            source_interner: common::Interner::default(),
            source_cache: Vec::new(),
            overlays: HashMap::default(),
            ast_cache: crate::ast_cache::AstCache::default(),
            program_files: HashMap::default(),
            include_tests: false,
            test_wrappers: false,
            contract_runs: 0,
            contract_sources: Vec::new(),
            keep_fns_in: None,
            auto_par: true,
            par_loop_grain_cap: None,
            hir_inline: None,
            early_free: None,
            deny_warnings: false,
            memory: common::MemoryStrategy::Counting,
            registered_strategy: None,
            allocator_hooks: Vec::new(),
            strategy_overrides: Vec::new(),
            memory_options: Default::default(),
            memory_flag: None,
            extra_dload_grants: Vec::new(),
            extra_dload_stems: Vec::new(),
            host_grants: HostGrants::deny_all(),
            opt_level: crate::OptLevel::Standard,
            contracts: None,
            debug_level: None,
            runs_mir: false,
            debugger_attached: false,
            collect_opt_stats: false,
            call_fold: true,
            compiler: std::cell::OnceCell::new(),
            pending_native_ids: Vec::new(),
            sink,
            diagnostics,
            messages_emitted: 0,
            progress: None,
            macro_host: crate::macros::default_host(),
            macro_stack: Vec::new(),
            expansion_program: false,
            generated_ranges: Vec::new(),
            parse_memo: None,
            derived_items: HashMap::default(),
        };
        pipeline.register_standard_host_natives();
        pipeline
    }

    /// Register `source` under `path` and emit a single producer [`Message`].
    ///
    /// Also records the message on the compiler so [`Self::messages`]
    /// includes discovery-time parse / module-not-found errors (not only
    /// typecheck diagnostics). Advances `messages_emitted` so a later
    /// [`Self::emit_new_messages_for`] does not re-forward the same text.
    fn emit_message(&mut self, path: &Path, source: &str, message: &Message) {
        self.compiler_lazy_mut().push_message(message.clone());
        self.messages_emitted = self.compiler_lazy_mut().get_messages().len();
        let file_id = self.sink.register_source(path, source);
        self.sink.emit(Diagnostic::from_message(message, file_id));
        if self.sink.had_errors() {
            self.failed = true;
        }
    }

    /// Report the compiler's new messages, about `file` as it is on disk:
    /// diagnostics in macro-generated code move to the macro's use site, what
    /// an `#[allow(…)]` covers is dropped, and a warning in the program's own
    /// code is an error under `--deny-warnings`.
    fn emit_new_messages_for(&mut self, file_id: SourceId, file: &Path) {
        let already = self.messages_emitted;
        let mut pending: Vec<Message> = self.compiler_lazy().get_messages()[already..]
            .iter()
            .map(|m| self.remap_generated(file, m))
            .collect();
        if pending.is_empty() {
            return;
        }
        if let Some(source) = self.ast_cache.get(file).map(|c| c.source().to_string()) {
            crate::allow::drop_allowed(&source, &mut pending);
        }
        if self.deny_warnings && self.is_own_file(file) {
            pending = pending.into_iter().map(crate::allow::deny).collect();
        }
        for msg in &pending {
            self.sink.emit(Diagnostic::from_message(msg, file_id));
        }
        self.compiler_lazy_mut().replace_messages(already, pending);
        self.messages_emitted = self.compiler_lazy().get_messages().len();
        if self.sink.had_errors() {
            self.failed = true;
        }
    }

    /// Whether `file` is the program's: not a dependency's (a `--package`
    /// directory, or under `.deps`) and not built into the compiler.
    fn is_own_file(&self, file: &Path) -> bool {
        crate::macros::embedded_module(file).is_none()
            && !file.components().any(|c| c.as_os_str() == ".deps")
            && self.packages.as_ref().is_none_or(|p| p.is_project_file(file))
    }

    /// Treat warnings in the program's own files as errors (`--deny-warnings`).
    pub fn set_deny_warnings(&mut self, deny: bool) {
        self.deny_warnings = deny;
    }

    /// E4: report each host call reachable from `main` / the tests that
    /// needs a capability this build was not granted, in its own file.
    /// False when there was one.
    fn check_capabilities(&mut self) -> bool {
        let granted = self.host_grants.caps();
        let found = self.compiler_lazy().capability_violations(granted);
        if found.is_empty() {
            return true;
        }
        for v in found {
            self.emit_located(&v.file, v.message());
        }
        self.failed = true;
        false
    }

    /// The program's strategy: `#[allocator(Type, ...)]` on the entry module's
    /// `fn main`, else `--memory`, else counting. Another module's `fn main`
    /// may not name one (decision 3 of `memory-strategy.md`), nor may the
    /// attribute disagree with the flag.
    fn choose_program_memory(&mut self, entry: &Path) -> Vec<(PathBuf, Message)> {
        use common::MemoryStrategy;
        let mut errors: Vec<(PathBuf, Message)> = Vec::new();
        // This registry belongs to one compilation, including every module
        // reached from the entry. Never share names across test files.
        let mut registry = HashMap::default();
        let mut attr = None;
        self.registered_strategy = None;
        self.allocator_hooks.clear();
        for item in &self.worklist {
            let path = &item.file;
            let Some(ast) = self.ast_cache.get(path).and_then(|c| c.ast()) else { continue };
            if let Some((name, span, args)) = crate::attrs::program_memory(ast) {
                if path == entry {
                    attr = Some((name, span, args));
                } else {
                    let text = "`#[allocator(...)]` or `#[memory(...)]` chooses the program's memory strategy, so only the entry module's `fn main` may carry it".to_string();
                    errors.push((path.clone(), Message::error(ErrorCode::MemoryStrategy, text, span.into_range())));
                }
            }
            if crate::macros::embedded_module(path).is_some() {
                continue;
            }
            let module = if path == entry { "" } else { item.namespace.as_deref().unwrap_or_default() };
            for (span, registration) in crate::strategy::registrations(ast) {
                let result = registration.and_then(|reg| {
                    let (key, ty) = (reg.key, reg.ty);
                    if MemoryStrategy::parse(key).is_ok() || MemoryStrategy::from_type_name(key).is_ok() || MemoryStrategy::from_type_name(ty).is_ok() {
                        return Err(format!("allocator name `{key}` is reserved for a built-in strategy"));
                    }
                    let qualified = if module.is_empty() { ty.to_owned() } else { format!("{module}::{ty}") };
                    let std::collections::hash_map::Entry::Vacant(slot) = registry.entry(key) else {
                        return Err(format!("duplicate allocator name `{key}` in this program"));
                    };
                    slot.insert((module, qualified, path.clone(), reg));
                    Ok(())
                });
                if let Err(text) = result {
                    errors.push((path.clone(), Message::error(ErrorCode::MemoryStrategy, text, span.into_range())));
                }
            }
        }
        // Project manifests can use the class name. Prefer explicit
        // registrations and resolve types by their full module path only.
        let flag = self.memory_flag.as_deref().map(|name| {
            if registry.contains_key(name) || MemoryStrategy::parse(name).is_ok() {
                return name;
            }
            if let Ok(policy) = MemoryStrategy::from_type_name(name) {
                return policy.name();
            }
            registry.iter().find_map(|(&key, (_, ty, _, _))| (ty == name).then_some(key)).unwrap_or(name)
        });
        let mut selected = None;
        if let Some((name, span, _)) = attr {
            let ast = self.ast_cache.get(entry).and_then(|c| c.ast());
            let qualified = ast.and_then(|a| crate::strategy::imported(a, name)).and_then(|(parts, original)| {
                let file = self.resolve_use(parts, original)?;
                let module = self.module_namespace(&file)?;
                Some(format!("{module}::{original}"))
            });
            let ty = qualified.as_deref().unwrap_or(name);
            match MemoryStrategy::from_type_name(name) {
                Ok(m) => selected = Some(m.name()),
                Err(text) => {
                    selected = registry.iter().find_map(|(&k, (_, t, _, _))| (t == ty).then_some(k));
                    if selected.is_none() {
                        errors.push((entry.to_owned(), Message::error(ErrorCode::MemoryStrategy, text, span.into_range())));
                    }
                }
            }
            if let (Some(key), Some(flag)) = (selected, flag)
                && flag != key
            {
                let text = format!("the selected strategy `{name}` disagrees with `--memory {flag}`");
                let mut msg = Message::error(ErrorCode::MemoryStrategy, text, span.into_range());
                msg.with_help(format!("drop the flag, or pass `--memory {key}`"));
                errors.push((entry.to_owned(), msg));
            }
        }
        let key = selected.or(flag).unwrap_or("rc");
        let range = attr.map_or(0..0, |(_, span, _)| span.into_range());
        let memory = match registry.get(key) {
            Some((module, qualified, _, reg)) => {
                if !self.host_grants.allows_memory(module) {
                    let text = format!("allocator `{key}` ({qualified}) requires `--allow-memory`");
                    errors.push((entry.to_owned(), Message::error(ErrorCode::HostCapDenied, text, range.clone())));
                }
                self.registered_strategy = Some((qualified.clone(), key.to_owned()));
                reg.policy
            }
            None => crate::strategy::builtin(key).unwrap_or_else(|text| {
                errors.push((entry.to_owned(), Message::error(ErrorCode::MemoryStrategy,
                    format!("{text} or a registered `#[memory_strategy(Name)]`"), range.clone())));
                MemoryStrategy::default()
            }),
        };
        let mut config = crate::strategy::Config::default();
        if let Some((_, _, args)) = attr {
            let fields = registry.get(key).and_then(|(_, _, path, reg)| {
                let ast = self.ast_cache.get(path)?.ast()?;
                Some(crate::strategy::fields(ast, reg.ty))
            }).unwrap_or_default();
            if let Err(text) = config.apply(args, memory, fields) {
                errors.push((entry.to_owned(), Message::error(ErrorCode::MemoryStrategy, text, range)));
            }
        }
        self.memory_options = config.options;
        if errors.is_empty() && let Some((_, qualified, path, reg)) = registry.get(key) {
            let cache = self.ast_cache.get_mut(path).unwrap();
            config.initialize(cache, reg.ty);
            match crate::strategy::overrides(cache, reg.ty, qualified, memory) {
                Ok(hooks) => self.allocator_hooks = hooks,
                Err(text) => errors.push((path.clone(), Message::error(ErrorCode::MemoryStrategy, text, 0..0))),
            }
        }
        self.use_memory(memory);
        errors
    }

    /// The `#[no_alloc]` check (`codegen/no_alloc.rs`) over the linked
    /// bodies, for the build's memory strategy. `false` when it refused.
    fn check_no_alloc(&mut self) -> bool {
        let found = self.compiler_lazy_mut().take_no_alloc_violations();
        if found.is_empty() {
            return true;
        }
        for v in found {
            self.emit_located(&v.file, v.message());
        }
        self.failed = true;
        false
    }

    /// Emit `message`, located in `file` as codegen recorded it.
    fn emit_located(&mut self, file: &str, message: Message) {
        {
            let rel = PathBuf::from(file);
            let path = if rel.is_absolute() || self.ast_cache.get(&rel).is_some() {
                rel.clone()
            } else {
                self.project_root.join(&rel)
            };
            let src = self
                .ast_cache
                .get(&path)
                .or_else(|| self.ast_cache.get(&rel))
                .map(|c| c.report_source())
                .or_else(|| self.overlays.get(&path).cloned())
                .or_else(|| std::fs::read_to_string(&path).ok())
                .unwrap_or_default();
            let file_id = self.sink.register_source(&path, &src);
            self.compiler_lazy_mut().push_message(message);
            self.emit_new_messages_for(file_id, &path);
        }
    }

    /// Emit a CLI / I/O style error with no source span.
    pub fn emit_spanless_error(&mut self, code: ErrorCode, message: impl Into<String>) {
        self.sink.emit(Diagnostic::error(message).with_code(code));
        self.failed = true;
    }

    /// Emit a warning with no source span (e.g. sink flush failure).
    pub fn emit_spanless_warning(&mut self, code: ErrorCode, message: impl Into<String>) {
        self.sink
            .emit(Diagnostic::warning(message.into()).with_code(code));
    }

    fn emit_module_not_found(
        &mut self,
        parent_file: &Path,
        parent_src: &str,
        range: std::ops::Range<usize>,
        detail: impl Into<String>,
    ) {
        let msg = Message::error(
            ErrorCode::IoError,
            format!("Module not found: {}", detail.into()),
            range,
        );
        self.emit_message(parent_file, parent_src, &msg);
        self.failed = true;
    }

    fn format_use_path(path: &[String], name: &str) -> String {
        if path.is_empty() {
            name.to_string()
        } else {
            format!("{}::{}", path.join("::"), name)
        }
    }

    /// Flush the diagnostic sink (required for SARIF / LSP buffered formats).
    pub fn finish_reporting(&mut self) -> std::io::Result<()> {
        self.sink.finish()
    }

    /// How many diagnostics (errors, warnings, notes) were reported so far.
    pub fn diagnostics_emitted(&self) -> usize {
        self.diagnostics.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// True if any error diagnostic was emitted or a hard pipeline failure
    /// was recorded (e.g. unreadable source file).
    pub fn had_errors(&self) -> bool {
        self.failed || self.sink.had_errors()
    }

    /// First pass: walk the AST and enqueue every
    /// referenced module file. We do this WITHOUT
    /// compiling (so the worklist is complete before
    /// we touch `self.compiler`). This avoids the
    /// `&mut self` recursion issue.
    ///
    /// `use foo::bar;` and `mod foo;` are both
    /// discovered. `use foo::bar::*;` (glob) is the
    /// same as `use foo::bar;` for discovery purposes:
    /// we just need to load `foo::bar` so the
    /// compiler can resolve the items.
    fn enqueue_uses(
        &mut self,
        parent_file: &Path,
        parent_src: &str,
        ast: &(SimpleSpan, Box<Expression<'_>>),
    ) {
        let use_range = ast.0.into_range();
        match ast.1.borrow() {
            Expression::Use { path, name, .. } => {
                // The embedded `macro` model is coil source shipped in the compiler.
                if let Some((file, module)) = crate::macros::embedded_use(path, name) {
                    self.note_hidden_module(module);
                    self.record_use_dep(parent_file, &file, use_range.clone());
                    self.enqueue_file(file);
                    return;
                }
                // A module that uses `io` gets its traits and `Stream`'s
                // impls of them, so `s.read(buf)` needs no import.
                if self.top_module(path, name) == "io" {
                    let file = crate::macros::stream_io_module_path();
                    if parent_file != file {
                        self.record_use_dep(parent_file, &file, use_range.clone());
                        self.enqueue_file(file);
                    }
                }
                // Compiler virtual modules (`prelude`, `ffi`, …) are not
                // `.coil` files, skip disk discovery for those paths.
                {
                    use crate::typechecking::VirtualModules;
                    let vm = VirtualModules::new();
                    if vm.resolves_use(path, name) {
                        return;
                    }
                }
                if name == "*" {
                    let segments = path.clone();
                    if let Some(last) = segments.last().cloned() {
                        let mut segments = segments;
                        segments.pop();
                        if let Some(file) =
                            self.resolve_use(&segments, &last)
                        {
                            self.record_use_dep(parent_file, &file, use_range.clone());
                            self.enqueue_file(file);
                        } else {
                            self.emit_module_not_found(
                                parent_file,
                                parent_src,
                                use_range,
                                format!("`use {}::*`", Self::format_use_path(path, "*")),
                            );
                        }
                    } else if let Some(file) =
                        self.resolve_mod(parent_file, "*")
                    {
                        self.record_use_dep(parent_file, &file, use_range.clone());
                        self.enqueue_file(file);
                    } else {
                        self.emit_module_not_found(parent_file, parent_src, use_range, "`use *`");
                    }
                } else if let Some(file) =
                    self.resolve_use(path, name)
                {
                    self.record_use_dep(parent_file, &file, use_range.clone());
                    self.enqueue_file(file);
                } else if let Some(help) = crate::typechecking::VirtualModules::removed_item(path, name) {
                    let mut msg = Message::error(
                        ErrorCode::UnknownFunction,
                        format!("`{}` was removed", Self::format_use_path(path, name)),
                        use_range,
                    );
                    msg.with_help(help.to_string());
                    self.emit_message(parent_file, parent_src, &msg);
                    self.failed = true;
                } else {
                    self.emit_module_not_found(
                        parent_file,
                        parent_src,
                        use_range,
                        format!("`use {}`", Self::format_use_path(path, name)),
                    );
                }
            }
            Expression::Module(name, _body) => {
                if let Some(file) = self.resolve_mod(parent_file, name) {
                    self.record_use_dep(parent_file, &file, use_range.clone());
                    self.enqueue_file(file);
                } else {
                    self.emit_module_not_found(
                        parent_file,
                        parent_src,
                        use_range,
                        format!("`mod {name}`"),
                    );
                }
            }
            Expression::Program(children)
            | Expression::Block(children)
            | Expression::Fragment(children) => {
                for child in children.iter() {
                    self.enqueue_uses(parent_file, parent_src, child);
                }
            }
            _ => (),
        }
    }

    /// Every module depends on the embedded `core` prelude (`Option`,
    /// `Result` and their methods).
    fn enqueue_core(&mut self, from: &Path) {
        let core = crate::macros::core_module_path();
        if from == core {
            return;
        }
        self.record_module_dep(from, &core);
        self.enqueue_file(core);
        // The `FORMAT` renderer a `format` lowers to calls of, which only
        // needs `core`.
        let fmt_render = crate::macros::fmt_render_module_path();
        if from != fmt_render {
            self.record_module_dep(from, &fmt_render);
            self.enqueue_file(fmt_render);
        }
    }

    /// Native code counts through the embedded hooks (memory strategies,
    /// step 3). The hooks already depend on the embedded renderer through
    /// enqueue_core. Like core, the renderer must not import them back.
    /// Both strategies' are taken in, as the program's strategy is known
    /// only once discovery is done; the tree shake keeps its own.
    fn enqueue_mem_hooks(&mut self, from: &Path) {
        let all = [crate::macros::mem_rc_module_path(), crate::macros::mem_arena_module_path(), crate::macros::mem_gc_module_path(), crate::macros::mem_region_module_path(), crate::macros::mem_slab_module_path()];
        if all.iter().any(|h| h == from)
            || from == crate::macros::core_module_path()
            || from == crate::macros::fmt_render_module_path()
        {
            return;
        }
        for hooks in all {
            self.record_module_dep(from, &hooks);
            self.enqueue_file(hooks);
        }
        // The runtime written in Coil, for a program that links it.
        let rt = crate::macros::rt_module_path();
        if crate::mir::coil_runtime() && from != rt {
            self.record_module_dep(from, &rt);
            self.enqueue_file(rt);
        }
    }

    /// Remember the program's own file for the built-in `module` that is
    /// used instead of it: an error about an item only the file has says so
    /// (#3691).
    fn note_hidden_module(&mut self, module: &'static str) {
        if self.hidden_modules.contains_key(module) {
            return;
        }
        let mut path: Vec<String> = module.split("::").map(str::to_string).collect();
        let file = path.pop().and_then(|last| self.resolve_use(&path, &last));
        self.hidden_modules.insert(module, file);
    }

    /// [`Self::record_module_dep`] of a `use` / `mod` at `range` in `from`.
    fn record_use_dep(&mut self, from: &Path, on: &Path, range: std::ops::Range<usize>) {
        self.module_dep_spans.entry((from.to_path_buf(), on.to_path_buf())).or_insert(range);
        if from == on {
            // A module that imports itself is a cycle of one (#2865): its
            // items are checked after its imports, so the `use` would find
            // none of them.
            let own = self.module_deps.entry(from.to_path_buf()).or_default();
            if !own.iter().any(|d| d == on) {
                own.push(on.to_path_buf());
            }
            return;
        }
        self.record_module_dep(from, on);
    }

    /// The first import cycle among the discovered modules (`a -> b -> a`,
    /// #2536): its modules, the first again at the end. Each module is checked after
    /// the modules it imports, so in a cycle the module checked first sees
    /// nothing the others declare. The search follows each module's imports
    /// in source order from the modules in discovery order, so the same
    /// program always reports the same cycle.
    fn import_cycle(&self) -> Option<Vec<PathBuf>> {
        let files: Vec<&PathBuf> = self.worklist.iter().map(|i| &i.file).collect();
        let deps = |file: &PathBuf| -> Vec<&PathBuf> {
            let mut out: Vec<&PathBuf> = Vec::new();
            for d in self.module_deps.get(file).into_iter().flatten() {
                if files.contains(&d) && !out.contains(&d) {
                    out.push(d);
                }
            }
            out
        };
        // 1: on the search path, 2: done (no cycle through it).
        let mut state: HashMap<&PathBuf, u8> = HashMap::default();
        for &root in &files {
            if state.contains_key(root) {
                continue;
            }
            let mut stack: Vec<(&PathBuf, Vec<&PathBuf>, usize)> = vec![(root, deps(root), 0)];
            state.insert(root, 1);
            while let Some((node, next, at)) = stack.last_mut() {
                let node = *node;
                let Some(&dep) = next.get(*at) else {
                    state.insert(node, 2);
                    stack.pop();
                    continue;
                };
                *at += 1;
                match state.get(dep) {
                    Some(1) => {
                        let from = stack.iter().position(|(f, ..)| *f == dep).expect("on the path");
                        return Some(stack[from..].iter().map(|(f, ..)| (*f).clone()).chain([dep.clone()]).collect());
                    }
                    Some(_) => {}
                    None => {
                        state.insert(dep, 1);
                        stack.push((dep, deps(dep), 0));
                    }
                }
            }
        }
        None
    }

    /// The error for import cycle `cycle` ([`Self::import_cycle`]), at the
    /// import of `cycle[1]` in `cycle[0]`, with that file and its source.
    fn import_cycle_error(&mut self, cycle: &[PathBuf]) -> (PathBuf, String, Message) {
        let src = self.read_source(&cycle[0]).unwrap_or_default();
        let name = |file: &PathBuf| {
            self.worklist
                .iter()
                .find(|i| &i.file == file)
                .and_then(|i| i.namespace.clone())
                .filter(|ns| !ns.is_empty())
                .or_else(|| file.file_stem().map(|s| s.to_string_lossy().into_owned()))
                .unwrap_or_else(|| file.display().to_string())
        };
        let path = cycle.iter().map(name).collect::<Vec<_>>().join(" -> ");
        // The statement's span runs on to the next line: the import alone.
        let mut range = self.module_dep_spans.get(&(cycle[0].clone(), cycle[1].clone())).cloned().unwrap_or(0..0);
        if let Some(text) = src.get(range.clone()) {
            range.end = range.start + text.trim_end().len();
        }
        if cycle.len() == 2 && cycle[0] == cycle[1] {
            let me = name(&cycle[0]);
            let mut msg = Message::error(ErrorCode::ImportCycle, format!("module `{me}` imports itself"), range);
            msg.with_help(format!(
                "the items `{me}` declares are in scope in it without a `use`; remove this import"
            ));
            return (cycle[0].clone(), src, msg);
        }
        let mut msg = Message::error(ErrorCode::ImportCycle, format!("import cycle: `{path}`"), range);
        msg.with_help(format!(
            "`{}` imports `{}`, and the imports lead back to it: a module is checked after the modules it imports, so modules cannot import each other, directly or through others; move what they share into a module of its own that each of them imports",
            name(&cycle[0]),
            name(&cycle[1]),
        ));
        (cycle[0].clone(), src, msg)
    }

    /// Report the first import cycle ([`Self::import_cycle`]) and fail the
    /// compile: no module of the program is checked then, as each one in
    /// the cycle would report the other's names missing. `true` if one was.
    fn report_import_cycle(&mut self) -> bool {
        let Some(cycle) = self.import_cycle() else {
            return false;
        };
        let (file, src, msg) = self.import_cycle_error(&cycle);
        self.emit_message(&file, &src, &msg);
        self.failed = true;
        true
    }

    /// Record that `from` `use`s/`mod`s `on` (compile `on` first).
    fn record_module_dep(&mut self, from: &Path, on: &Path) {
        if from == on {
            return;
        }
        self.module_deps
            .entry(from.to_path_buf())
            .or_default()
            .push(on.to_path_buf());
    }

    /// Drain the worklist into dependency order (callees before callers).
    ///
    /// Discovery's scan/re-enqueue rotation does not preserve LIFO depth, so a
    /// plain `pop_back` can compile the entry before `io::sync` when another
    /// module appears first in the entry's `use` list. Kahn topo-sort on the
    /// recorded `use`/`mod` edges; on cycles, append leftovers with the entry
    /// last.
    fn worklist_in_dependency_order(&mut self) -> Vec<WorkItem> {
        let items: Vec<WorkItem> = self.worklist.drain(..).collect();
        if items.len() <= 1 {
            return items;
        }
        let path_set: rustc_hash::FxHashSet<PathBuf> =
            items.iter().map(|i| i.file.clone()).collect();
        let mut remaining: HashMap<PathBuf, usize> = HashMap::default();
        let mut dependents: HashMap<PathBuf, Vec<PathBuf>> = HashMap::default();
        for item in &items {
            let deps: Vec<PathBuf> = self
                .module_deps
                .get(&item.file)
                .map(|deps| {
                    deps.iter()
                        .filter(|d| path_set.contains(*d))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            // Dedup deps so diamond edges don't inflate the counter.
            let mut uniq = deps;
            uniq.sort();
            uniq.dedup();
            remaining.insert(item.file.clone(), uniq.len());
            for d in uniq {
                dependents.entry(d).or_default().push(item.file.clone());
            }
        }
        let entry = self.entry_file.clone();
        // Seed in worklist order, not `remaining`'s hash order: modules with
        // no edge between them must still come out the same way every run,
        // or the archive's function layout changes between builds (#605).
        let mut ready: Vec<PathBuf> = items
            .iter()
            .filter(|i| remaining.get(&i.file) == Some(&0))
            .map(|i| i.file.clone())
            .collect();
        let mut order_paths: Vec<PathBuf> = Vec::with_capacity(items.len());
        while !ready.is_empty() {
            // Prefer non-entry when several modules are ready so the program
            // root stays last among otherwise unordered roots.
            let idx = ready
                .iter()
                .position(|p| entry.as_ref() != Some(p))
                .unwrap_or(0);
            let p = ready.swap_remove(idx);
            if let Some(children) = dependents.get(&p) {
                for child in children {
                    if let Some(n) = remaining.get_mut(child) {
                        *n = n.saturating_sub(1);
                        if *n == 0 {
                            ready.push(child.clone());
                        }
                    }
                }
            }
            order_paths.push(p);
        }
        if order_paths.len() < items.len() {
            for item in &items {
                if !order_paths.contains(&item.file) {
                    order_paths.push(item.file.clone());
                }
            }
            if let Some(ref e) = entry
                && let Some(i) = order_paths.iter().position(|p| p == e) {
                    let last = order_paths.remove(i);
                    order_paths.push(last);
                }
        }
        let mut by_path: HashMap<PathBuf, WorkItem> =
            items.into_iter().map(|i| (i.file.clone(), i)).collect();
        order_paths
            .into_iter()
            .filter_map(|p| by_path.remove(&p))
            .collect()
    }

    /// Add `file` to the worklist if not already
    /// processed. Computes and caches the file's
    /// namespace.
    fn enqueue_file(&mut self, file: PathBuf) {
        // Linear scan: typical projects have <100 files
        // and a Vec scan is faster than hashing each
        // PathBuf. Mark the file as processed
        // immediately so concurrent enqueues from
        // `discover_all` don't re-add it.
        if self.processed.contains(&file) {
            return;
        }
        // An embedded module (the core prelude, the counting hooks every
        // module takes in) has its own name wherever the roots are.
        let ns = match crate::macros::embedded_module(&file) {
            Some(module) => Some(module.to_string()),
            None => self.module_namespace(&file),
        };
        self.processed.push(file.clone());
        self.worklist.push_back(WorkItem {
            file: file.clone(),
            namespace: ns.clone(),
        });
    }

    /// Read the source text for `file`, populating the
    /// `source_cache` so the second read (in
    /// `compile_file`) is a no-op. Returns `None` if
    /// the file can't be read; the caller records the
    /// error and bails.
    fn read_source(&mut self, file: &Path) -> Option<String> {
        if let Some(text) = self.overlays.get(file) {
            return Some(text.clone());
        }
        if let Some(text) = crate::macros::embedded_source(file) {
            return Some(text.to_string());
        }
        // Intern the path. Repeated calls with the same
        // path return the same id; new paths extend the
        // interner's storage. The id is a `u32` (Copy),
        // not a `PathBuf` (heap-allocated), so the
        // lookup is cheaper than a HashMap key.
        let id = self.source_interner.intern(file.to_path_buf());
        // Resize the cache if this is a fresh path.
        // We extend Vec length up to (id + 1) with
        // `None` placeholders so the indexed lookup
        // below is bounds-checked by Rust (panics if
        // id is out of range, which it isn't by
        // construction).
        if self.source_cache.len() <= id {
            self.source_cache.resize(id + 1, None);
        }
        if let Some(cached) = self.source_cache[id].as_ref() {
            return Some(cached.clone());
        }
        match std::fs::read_to_string(file) {
            Ok(s) => {
                self.source_cache[id] = Some(s.clone());
                Some(s)
            }
            Err(_) => None,
        }
    }

    fn reset_session(&mut self) {
        self.failed = false;
        self.package_errors.clear();
        self.processed.clear();
        self.worklist.clear();
        self.module_deps.clear();
        self.module_dep_spans.clear();
        self.hidden_modules.clear();
        self.ast_cache.clear();
        self.generated_ranges.clear();
        self.derived_items.clear();
        self.contract_sources.clear();
        if let Some(c) = self.compiler.get_mut() {
            c.clear_fn_value_escaped_program();
            c.set_program_finalizers_resize(None);
            c.set_written_names_program(None);
            c.set_program_signal_handlers(false);
        }
    }

    /// Walk every cached AST before emit so two-slot RETURN cannot be
    /// chosen for a function whose address is taken in another file of this
    /// compile.
    fn seed_fn_value_escapes(&mut self) {
        let mut names = HashSet::default();
        // A finalizer in any file runs at every file's allocation safepoints.
        let mut finalizers_resize = false;
        let mut written = HashSet::default();
        let mut signal_handlers = false;
        for (path, cached) in self.ast_cache.iter() {
            if let Some(ast) = cached.ast() {
                signal_handlers |= crate::macros::embedded_module(path).is_none()
                    && crate::typechecking::control_flow::registers_signal_handlers(ast);
                crate::static_writes::collect_written_names(ast, &mut written);
                crate::typechecking::fn_value_escape::collect_fn_value_escaped(ast, &mut names);
                finalizers_resize |= crate::typechecking::purity::finalizer_may_resize(ast);
            }
        }
        let compiler = self.compiler_lazy_mut();
        compiler.set_fn_value_escaped_program(names);
        compiler.set_program_finalizers_resize(Some(finalizers_resize));
        compiler.set_written_names_program(Some(written));
        compiler.set_program_signal_handlers(signal_handlers);
    }

    /// Compile every discovered module in dependency order.
    fn compile_discovered_modules(&mut self) {
        if self.report_import_cycle() {
            return;
        }
        self.seed_fn_value_escapes();
        let order = self.worklist_in_dependency_order();
        self.step(CompileStep::Modules(order.len()));
        let last = order.len().saturating_sub(1);
        for (n, item) in order.into_iter().enumerate() {
            let is_entry = self
                .entry_file
                .as_ref()
                .map(|e| *e == item.file)
                .unwrap_or(false);
            self.step(CompileStep::Module(&item.file));
            self.compiler_lazy_mut().set_last_module(n == last);
            self.compile_file(item, is_entry);
        }
    }

    /// Tell [`Self::set_progress`]'s callback about `step`.
    fn step(&self, step: CompileStep<'_>) {
        if let Some(progress) = &self.progress {
            progress(step);
        }
    }

    /// Call `progress` as [`Self::compile_src_from_file`] goes: the module
    /// count once discovery is done, each module as it starts, then
    /// linking.
    pub fn set_progress(&mut self, progress: Option<CompileProgress>) {
        self.progress = progress;
    }

    /// Parse (and expand) `file` into [`Self::ast_cache`]. Returns false on I/O.
    fn fill_ast_cache(&mut self, file: &Path) -> bool {
        if let Some(cached) = self.ast_cache.get(file) {
            if let Some(overlay) = self.overlays.get(file) {
                if cached.source() == overlay.as_str() {
                    return true;
                }
            } else {
                return true;
            }
        }
        let Some(source) = self.read_source(file) else {
            return false;
        };
        let module = self.namespace_for(file);
        let facts = self.host_grants.target_facts();
        let cached = parse_and_expand(file, source, &module, self.parse_memo.as_ref(), &facts);
        self.keep_ast(file, cached);
        true
    }

    /// Parse the files on the worklist no one has reached yet, side by side.
    /// Each stands alone until it is checked; [`Self::fill_ast_cache`] then
    /// finds them.
    fn parse_ahead(&mut self) {
        if cfg!(target_family = "wasm") {
            return;
        }
        let queued: Vec<PathBuf> = self.worklist.iter().map(|item| item.file.clone()).collect();
        let mut jobs = Vec::new();
        for file in queued {
            if self.ast_cache.get(&file).is_none()
                && !self.overlays.contains_key(&file)
                && let Some(source) = self.read_source(&file)
            {
                let module = self.namespace_for(&file);
                jobs.push((file, source, module));
            }
        }
        if jobs.len() > 1 {
            for (file, cached) in parse_all(jobs, self.parse_memo.as_ref(), &self.host_grants.target_facts()) {
                self.keep_ast(&file, cached);
            }
        }
    }

    /// Keep `cached`, the parsed and expanded `file`.
    fn keep_ast(&mut self, file: &Path, mut cached: crate::ast_cache::CachedAst) {
        // A provider's macros run only in the expansion program. The entry
        // file keeps them so its macro bodies are still checked.
        if !self.expansion_program
            && self.entry_file.as_deref() != Some(file)
            && !cached.macro_decls().is_empty()
        {
            let decls = cached.macro_decls().to_vec();
            let source = cached.source().to_string();
            if let Some(ast) = cached.ast_mut() {
                crate::macros::strip_compile_time_items(ast, &source, &decls);
            }
        }
        if self.packages.is_some()
            && let Some(ast) = cached.ast_mut()
        {
            let errors = self.canonicalize_uses(file, ast);
            if !errors.is_empty() {
                self.package_errors.insert(file.to_path_buf(), errors);
            }
        }
        self.ast_cache.insert(file.to_path_buf(), cached);
    }

    /// Parse → expand → check one file. Used by compile and `typecheck_project`.
    fn parse_expand_check_file(
        &mut self,
        file: &Path,
        module: &str,
        strip_tests: bool,
    ) -> bool {
        self.sync_host_caps();
        if !self.fill_ast_cache(file) {
            self.emit_spanless_error(
                ErrorCode::IoError,
                format!("Failed to read file `{}`", file.display()),
            );
            self.failed = true;
            return false;
        }
        if let Some(err) = self
            .ast_cache
            .get(file)
            .and_then(|c| c.parse_error().cloned())
        {
            let src = self.ast_cache.get(file).unwrap().source().to_string();
            self.emit_message(file, &src, &err);
            self.failed = true;
            return false;
        }
        if self.ast_cache.get(file).is_some_and(|c| c.checked()) {
            return true;
        }
        let macro_imports = self.macro_import_names(file);
        // `... xs` templates of modules checked so far (#1386).
        let foreign: Vec<crate::variadic::ForeignTemplate<'static>> = self
            .ast_cache
            .values()
            .flat_map(|c| c.variadic_templates().iter().cloned())
            .collect();
        let hidden = self.hidden_modules.iter().filter_map(|(m, f)| Some((m.to_string(), f.clone()?))).collect();
        let _ = self.compiler_lazy_mut();
        let compiler = self.compiler.get_mut().expect("compiler initialized");
        compiler.checker_mut().set_macro_imports(macro_imports);
        compiler.checker_mut().set_hidden_modules(hidden);
        let cached = self.ast_cache.get_mut(file).expect("filled");
        if strip_tests && let Some(ast) = cached.ast_mut() {
            crate::strip_tests::strip_test_declarations(ast);
        }
        if cached.expanded() {
            let expand = cached.take_expand();
            compiler.apply_expand_result(expand, module);
        } else if let Some(ast) = cached.ast_mut() {
            let expand = crate::attrs::expand_source_in(ast, module);
            compiler.apply_expand_result(expand, module);
        }
        if let Some(ast) = cached.ast_mut() {
            let templates = compiler.typecheck_module_with(module, ast, &foreign);
            if !module.is_empty() && !templates.is_empty() {
                let names: Vec<&str> =
                    templates.iter().filter_map(crate::variadic::template_name).collect();
                let uses = crate::variadic::copy_scope(module, ast, &names);
                let exported = templates
                    .into_iter()
                    .filter_map(|function| {
                        let name = crate::variadic::template_name(&function)?.to_string();
                        Some(crate::variadic::ForeignTemplate {
                            module: module.to_string(),
                            name,
                            function,
                            uses: uses.clone(),
                        })
                    })
                    .collect();
                cached.set_variadic_templates(exported);
            }
        }
        cached.mark_checked();
        true
    }

    /// Parse `use`/`mod` edges into the worklist (`processed` dedupes; `failed` on parse error).
    fn discover_all(&mut self) {
        // Scan each worklist file once (`already_scanned`), re-enqueue at the
        // back for the compile pass. `enqueue_file` dedupes via `processed`.
        let mut already_scanned: Vec<PathBuf> = Vec::new();
        while let Some(item) = self.worklist.pop_front() {
            let file = item.file.clone();
            if already_scanned.contains(&file) {
                // Already scanned; keep on worklist for the compile pass.
                self.worklist.push_back(item);
                if self
                    .worklist
                    .iter()
                    .all(|w| already_scanned.contains(&w.file))
                {
                    break;
                }
                continue;
            }
            already_scanned.push(file.clone());
            if self.ast_cache.get(&file).is_none() {
                self.parse_ahead();
            }
            if !self.fill_ast_cache(&file) {
                self.emit_spanless_error(
                    ErrorCode::IoError,
                    format!("Failed to read file `{}`", file.display()),
                );
                self.failed = true;
                continue;
            }
            if let Some(err) = self
                .ast_cache
                .get(&file)
                .and_then(|c| c.parse_error().cloned())
            {
                // Emit once here. Do NOT re-enqueue: compile_file
                // would parse again and duplicate the same report.
                let src = self.ast_cache.get(&file).unwrap().source().to_string();
                self.emit_message(&file, &src, &err);
                self.failed = true;
                continue;
            }
            // Re-enqueue only after a successful parse so the compile
            // pass can topo-sort dependencies ahead of callers.
            self.worklist.push_back(item);
            let src = self.ast_cache.get(&file).unwrap().source().to_string();
            for msg in self.package_errors.remove(&file).unwrap_or_default() {
                self.emit_message(&file, &src, &msg);
                self.failed = true;
            }
            let ast_ptr = self
                .ast_cache
                .get(&file)
                .and_then(|c| c.ast())
                .map(|a| a as *const _);
            if let Some(ptr) = ast_ptr {
                // SAFETY: enqueue_uses mutates worklist / processed / deps / the
                // sink, not `ast_cache`. The pointer stays valid for this call.
                self.enqueue_uses(&file, &src, unsafe { &*ptr });
            }
            self.enqueue_core(&file);
            self.enqueue_mem_hooks(&file);
            // Only stop when every worklist entry has been
            // scanned. Length-stable checks alone are wrong:
            // scanning the first of two deps (`use a::*; use
            // b::*;`) adds nothing new while `b` is still
            // unscanned, glob expansion then sees an empty
            // functions table for that module.
            if self
                .worklist
                .iter()
                .all(|w| already_scanned.contains(&w.file))
            {
                break;
            }
        }
        self.resolve_reexports();
    }

    /// Compile a single file. Parse/expand/check come from
    /// [`Self::parse_expand_check_file`] (shared with typecheck).
    fn compile_file(&mut self, item: WorkItem, is_entry: bool) {
        let file = item.file.clone();
        // The ENTRY file is special: it's the program root
        // and lives in the top-level namespace (no
        // prefix). Non-entry files get their path-derived
        // namespace so they can be referred to by their
        // fully qualified name (e.g., `builtins::core::ffi::dload`).
        let namespace = if is_entry {
            String::new()
        } else {
            item.namespace.unwrap_or_else(|| {
                // File is outside any search root. Use
                // the bare file stem as the namespace.
                file.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("anonymous")
                    .to_string()
            })
        };

        let messages_before = self.compiler_lazy().get_messages().len();
        if !self.parse_expand_check_file(&file, &namespace, !self.include_tests) {
            self.failed = true;
            return;
        }
        // Codegen of a module the checker rejected only restates the same
        // mistakes in its own words (`x` undefined after a rejected `const`
        // assignment, an unknown function reported twice): skip it.
        let check_failed = self.compiler_lazy().get_messages()[messages_before..]
            .iter()
            .any(|m| *m.kind() == reporting::MessageKind::ERROR);

        let rel = relative_to(&file, &self.project_root);
        let _ = self.compiler_lazy_mut();
        self.compiler
            .get_mut()
            .expect("compiler initialized")
            .set_source_file(rel);

        // `compile_prepared_module`: expand/check already ran.
        if !check_failed {
            let compiler = self.compiler.get_mut().expect("compiler initialized");
            let cached = self
                .ast_cache
                .get_mut(&file)
                .expect("parse_expand_check_file filled cache");
            compiler.set_source_text(cached.source());
            let ast = cached.ast_mut().expect("parsed");
            let begun = compiler.compile_prepared_module_begin(namespace.as_str(), ast);
            // The other modules' method clones this one calls compile
            // first, for its typed inlining to splice.
            if begun {
                self.emit_foreign_clones();
            }
            let compiler = self.compiler.get_mut().expect("compiler initialized");
            let cached = self
                .ast_cache
                .get_mut(&file)
                .expect("parse_expand_check_file filled cache");
            let ast = cached.ast_mut().expect("parsed");
            if begun {
                compiler.compile_prepared_module_finish(namespace.as_str(), ast);
            }
            let seq = compiler.program_seq();
            if !compiler.may_clone_from(seq) {
                cached.release_tree();
            }
            self.program_files.insert(seq, file.clone());
            self.emit_foreign_clones();
        }

        let src = self
            .ast_cache
            .get(&file)
            .map(|c| c.report_source())
            .unwrap_or_default();
        let file_id = self.sink.register_source(&file, &src);
        self.emit_new_messages_for(file_id, &file);
        if self.had_errors() {
            self.failed = true;
        }
    }

    /// Compile the clones of earlier modules' methods the module just
    /// compiled asked for, each from its module's AST.
    fn emit_foreign_clones(&mut self) {
        let Some(compiler) = self.compiler.get_mut() else {
            return;
        };
        let seqs = compiler.foreign_clone_programs();
        if seqs.is_empty() {
            return;
        }
        let asts: Vec<_> = seqs
            .into_iter()
            .filter_map(|seq| Some((seq, self.ast_cache.get(self.program_files.get(&seq)?)?.ast()?)))
            .collect();
        compiler.emit_foreign_clones(&asts);
    }

    /// Compile a parsed AST and return the code.
    ///
    /// Does **not** emit when the checker rejected the program (B2).
    /// Ill-typed examples belong in diagnostics fixtures, not here.
    pub fn compile_test(
        &mut self,
        module: &str,
        ast: &mut (SimpleSpan, Box<Expression<'_>>),
    ) -> Vec<u64> {
        crate::hir::set_contract_level(self.contracts());
        self.compiler_lazy_mut().compile(module, ast);
        let rejected = self
            .compiler_lazy()
            .get_messages()
            .iter()
            .any(|m| *m.kind() == reporting::MessageKind::ERROR);
        if rejected {
            return Vec::new();
        }

        self.compiler_lazy_mut().constants().to_vec()
    }

    /// Compile `src` as the entry file `<input>.coil`, its `use`s read from
    /// disk.
    pub fn compile_src(&mut self, src: &str) -> Result<Vec<u64>, CompileFail> {
        // As a file, so derives, attribute and function-style macros and
        // trait contract copies (which run in the discovery stage, on cached
        // files) see it.
        let path = PathBuf::from("<input>.coil");
        self.overlays.insert(path.clone(), src.to_string());
        let result = self.compile_src_from_file(path.to_str().expect("utf-8 path"));
        self.overlays.remove(&path);
        result
    }

    /// A capture for [`Self::compute_consts`], when the macro host runs MIR:
    /// it has to open before the bodies are lowered, and it closes with the
    /// compile however that ends.
    fn comptime_capture(&self) -> Option<crate::mir::ComptimeCapture> {
        self.macro_host.as_ref().is_some_and(|h| h.runs_mir()).then(crate::mir::ComptimeCapture::open)
    }

    /// Compute every `const` and pure `static let` initializer on the
    /// compile-time interpreter and replace its startup call with the computed value
    /// (`RestoreSnapshot`). A const's failure is E0134 at the const; a
    /// `static let` that fails keeps its startup initializer. At `-O2` and
    /// above, pure calls with constant arguments are computed too and
    /// replaced with their values; one that fails stays a call. Without a macro host (no runtime linked)
    /// consts keep their startup initializers. `entry_src` is the text of an
    /// in-memory entry, which has no file to read.
    fn compute_consts(&mut self, entry_src: Option<(&Path, &str)>) {
        let consts: Vec<_> = self
            .compiler_lazy()
            .comptime_consts()
            .into_iter()
            .filter(|c| c.entry.is_some())
            .collect();
        let mut sites = if self.call_fold && self.compiler_lazy().call_fold_on() { self.compiler_lazy().fold_sites() } else { Vec::new() };
        // A call in a `const` or `comptime` initializer is computed with it,
        // within the explicit budget (coil-lang#1918).
        let explicit: HashSet<u32> = consts.iter().filter(|c| !c.silent).filter_map(|c| c.entry).collect();
        let symbols = self.compiler_lazy().fn_debug_symbols();
        sites.retain(|(call, _)| !symbols.iter().any(|s| s.name == call.body && explicit.contains(&s.body_id)));
        if consts.is_empty() && sites.is_empty() {
            return;
        }
        let Some(host) = self.macro_host.clone() else {
            return;
        };
        let started = std::time::Instant::now();
        let kinds = self.static_word_kinds();
        // Each module's grants once.
        let mut io: Vec<crate::macros::ComptimeIo> = Vec::new();
        let mut io_of: HashMap<&str, u32> = HashMap::default();
        let mut evals: Vec<crate::macros::ConstEval> = consts
            .iter()
            .map(|c| crate::macros::ConstEval {
                entry: c.entry.unwrap_or_default(),
                slot: c.slot,
                kind: kinds.get(c.slot as usize).copied().unwrap_or(common::WORD_UNKNOWN),
                silent: c.silent,
                startup_ok: !c.silent && !crate::comptime_expr::is_comptime_const(short_name(&c.fqn)),
                io: *io_of.entry(c.fqn.rsplit_once("::").map_or("", |(m, _)| m)).or_insert_with_key(|module| {
                    io.push(self.host_grants.comptime_io_for(module));
                    io.len() as u32 - 1
                }),
                cached: None,
                record: false,
            })
            .collect();
        let mut cache = ConstCache::default();
        self.load_cached_consts(&consts, &mut evals, &io, &mut cache);
        let program = crate::macros::CompiledExpansion {
            constants: std::sync::Arc::new(self.compiler_lazy().constants().to_vec()),
            strings: std::sync::Arc::new(self.compiler_lazy().strings().to_vec()),
            static_slot_count: self.compiler_lazy().static_slot_count(),
            // The evaluator finds each body by its symbol, whatever `-g` keeps.
            program_debug: self.program_debug_full(),
            class_word_kinds: self.class_word_kinds(),
            static_word_kinds: std::sync::Arc::new(kinds.clone()),
            mir: std::sync::Arc::new(if host.runs_mir() { crate::mir::peek_native_capture() } else { Vec::new() }),
            runnable: std::sync::OnceLock::new(),
        };
        let limits = self.host_grants.comptime;
        // One evaluation per distinct call.
        let mut folds: Vec<crate::macros::FoldCall> = Vec::new();
        let mut index: HashMap<crate::macros::FoldCall, usize> = HashMap::default();
        let site_calls: Vec<usize> = sites
            .iter()
            .map(|(_, call)| {
                *index.entry(call.clone()).or_insert_with(|| {
                    folds.push(call.clone());
                    folds.len() - 1
                })
            })
            .collect();
        let outcome = host.eval_consts(&program, &evals, &folds, &limits, &io);
        let cached = evals.iter().filter(|e| e.cached.is_some()).count();
        crate::opt::note_comptime_consts(evals.len(), cached, folds.len(), started.elapsed().as_micros() as u64);
        match outcome {
            Ok(outcome) => {
                self.store_cached_consts(&consts, &outcome.records, &cache, entry_src);
                let folded: Vec<_> = sites
                    .iter()
                    .zip(&site_calls)
                    .filter_map(|((call, _), &i)| Some((call.clone(), outcome.folded.get(i)?.clone()?)))
                    .collect();
                self.compiler_lazy_mut().apply_call_folds(folded);
                self.note_fold_budget(&sites, &site_calls, &outcome.over_budget, entry_src);
                let const_sites: Vec<(u32, u32)> = evals
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !outcome.skipped.contains(i))
                    .map(|(_, e)| (e.entry, e.slot))
                    .collect();
                if const_sites.is_empty() {
                    return;
                }
                let applied = self.compiler_lazy_mut().apply_const_snapshot(&const_sites, &outcome.snapshot.encode());
                debug_assert!(applied, "const setup calls not found in the setup region");
            }
            Err(crate::macros::ConstEvalError::Failed { index, reason }) => {
                let c = &consts[index];
                let text = format!(
                    "{} could not be computed while compiling: {reason}",
                    crate::comptime_expr::describe(short_name(&c.fqn))
                );
                self.emit_const_error(c, text, entry_src);
            }
            Err(crate::macros::ConstEvalError::Unsnapshottable(e)) => {
                let c = &consts[e.root];
                let short = short_name(&c.fqn);
                let root = if crate::comptime_expr::is_comptime_const(short) { "value" } else { short };
                let at = self.snap_path_text(root, &e.path);
                let text = format!(
                    "{} cannot keep its value: `{at}` is {}, which exists only while a program runs",
                    crate::comptime_expr::describe(short),
                    e.what
                );
                self.emit_const_error(c, text, entry_src);
            }
        }
    }

    /// Fill `evals[i].cached` from the result cache, or mark the const to
    /// be recorded (comptime step 7). Only explicit consts that may do IO
    /// are cached: pure ones give the same value every time.
    fn load_cached_consts(
        &self,
        consts: &[crate::codegen::ComptimeConst],
        evals: &mut [crate::macros::ConstEval],
        io: &[crate::macros::ComptimeIo],
        cache: &mut ConstCache,
    ) {
        use crate::comptime_cache as cc;
        let config = &self.host_grants.comptime_cache;
        let Some(dir) = config.resolved_dir() else { return };
        cache.keys = vec![None; consts.len()];
        cache.old = vec![None; consts.len()];
        for (i, (c, e)) in consts.iter().zip(evals.iter_mut()).enumerate() {
            let grants = &io[e.io as usize];
            let Some(file) = c.file.as_ref().filter(|_| !c.silent && grants.effects() != 0) else { continue };
            if cache.types.is_none() {
                let keys = self.compiler_lazy().checker().type_id_keys();
                cache.ids = keys.iter().map(|(id, k)| (k.clone(), *id)).collect();
                cache.types = Some(keys.into_iter().collect());
                cache.fields = self.class_word_kinds().iter().map(|c| (c.type_id, c.kinds.len())).collect();
            }
            let mut key = cc::Key::new("const");
            key.text(&c.fqn);
            key.u64(u64::from(e.kind));
            key.grants(grants);
            self.key_sources(std::slice::from_ref(file), &mut key);
            let key = key.finish();
            let entry = cc::load(&dir, &key).filter(cc::still_valid);
            let snapshot = entry.as_ref().and_then(|entry| cache.snapshot(entry, e.slot));
            match snapshot {
                Some(s) if !(config.refresh && entry.as_ref().is_some_and(cc::uses_outside)) => {
                    e.cached = Some(std::sync::Arc::new(s));
                }
                _ => {
                    e.record = true;
                    cache.old[i] = snapshot;
                }
            }
            cache.keys[i] = Some(key);
        }
        cache.dir = Some(dir);
    }

    /// Keep the recorded consts' values, and with `--comptime-refresh` say
    /// which differ from the cached ones.
    fn store_cached_consts(
        &mut self,
        consts: &[crate::codegen::ComptimeConst],
        records: &[crate::macros::ConstRecord],
        cache: &ConstCache,
        entry_src: Option<(&Path, &str)>,
    ) {
        use crate::comptime_cache as cc;
        let (Some(dir), Some(types)) = (&cache.dir, &cache.types) else { return };
        for r in records {
            let Some(key) = cache.keys.get(r.index).cloned().flatten() else { continue };
            let c = &consts[r.index];
            if !cc::cacheable(&r.accesses) {
                continue;
            }
            let Some(table) = cc::type_table(&r.snapshot, types) else { continue };
            let entry = cc::Entry {
                name: c.fqn.clone(),
                accesses: r.accesses.clone(),
                value: cc::Value::Snapshot { types: table, words: r.snapshot.encode() },
            };
            cc::store(dir, &key, &entry);
            let old = cache.old.get(r.index).and_then(|o| o.as_ref());
            if self.host_grants.comptime_cache.refresh && old.is_some_and(|o| *o != r.snapshot) {
                let what = crate::comptime_expr::describe(short_name(&c.fqn));
                let mut msg = Message::info(
                    ErrorCode::ComptimeResultChanged,
                    format!("{what} has a new value: computed again with `--comptime-refresh`, it differs from the cached one"),
                    c.span.clone(),
                );
                msg.with_help("what it read from the environment or a program changed since it was cached".to_string());
                self.emit_const_message(c, &msg, entry_src);
            }
        }
    }

    /// `NAME.field[3].0` for a snapshot path from const `NAME`.
    fn snap_path_text(&self, name: &str, path: &[common::SnapStep]) -> String {
        let mut out = name.to_string();
        for step in path {
            match *step {
                common::SnapStep::Element(i) => out.push_str(&format!("[{i}]")),
                common::SnapStep::TupleElement(i) => out.push_str(&format!(".{i}")),
                common::SnapStep::Payload(i) => out.push_str(&format!(" (variant field {i})")),
                common::SnapStep::Field { type_id, index } => {
                    match self.compiler_lazy().checker().typed_field_name(type_id, index) {
                        Some(f) => out.push_str(&format!(".{f}")),
                        None => out.push_str(&format!(" (field {index})")),
                    }
                }
            }
        }
        out
    }

    fn emit_const_error(&mut self, c: &crate::codegen::ComptimeConst, text: String, entry_src: Option<(&Path, &str)>) {
        let refused = text.contains("while compiling needs `--comptime-");
        let offline = text.contains("with `--comptime-offline`");
        let mut msg = Message::error(ErrorCode::ConstNotComputable, text, c.span.clone());
        msg.with_help(if refused {
            "the build decides which files, environment variables and programs compile-time code may use".to_string()
        } else if offline {
            "an offline build uses the results kept in the compile-time cache (`--comptime-cache`)".to_string()
        } else if crate::comptime_expr::is_comptime_const(&c.fqn) {
            "a `comptime` expression is computed while compiling; without `comptime` it is computed when the program runs".to_string()
        } else {
            "a `const` is computed while compiling; use `static let` to compute it when the program starts".to_string()
        });
        self.emit_const_message(c, &msg, entry_src);
    }

    /// E0138 at each call that automatic folding gave up on because it
    /// ran out of the silent tier's steps: `comptime` would compute it
    /// (coil-lang#1918). `over` lists those calls with the microseconds
    /// each ran before it stopped.
    fn note_fold_budget(
        &mut self,
        sites: &[(crate::mir::ConstCall, crate::macros::FoldCall)],
        site_calls: &[usize],
        over: &[(usize, u64)],
        entry_src: Option<(&Path, &str)>,
    ) {
        if over.is_empty() {
            return;
        }
        let files = self.compiler_lazy().source_files_list();
        let mut seen = HashSet::default();
        for ((site, _), call) in sites.iter().zip(site_calls) {
            let Some(&(_, micros)) = over.iter().find(|(i, _)| i == call) else { continue };
            let loc = site.loc;
            if !loc.is_known() {
                continue;
            }
            if !seen.insert((loc.file, loc.start_byte, loc.end_byte)) {
                continue;
            }
            let Some(stored) = files.get(loc.file as usize) else { continue };
            // Code a macro generated has no spelling in the source to suggest.
            let generated = self.generated_ranges.iter().any(|g| {
                g.range.contains(&(loc.start_byte as usize)) && source_file_matches_generated(stored, &g.file)
            });
            if generated {
                continue;
            }
            let file = PathBuf::from(stored);
            let text = match entry_src {
                Some((p, src)) if p == file => Some(src.to_string()),
                _ => self.overlays.get(&file).cloned().or_else(|| std::fs::read_to_string(&file).ok()),
            };
            let Some(text) = text else { continue };
            let span = loc.start_byte as usize..loc.end_byte as usize;
            let Some(call_text) = text.get(span.clone()).map(str::trim).filter(|t| !t.is_empty()) else { continue };
            let mut msg = Message::info(
                ErrorCode::ComptimeFoldBudget,
                format!("`{call_text}` could be computed while compiling, but it runs longer than automatic folding allows"),
                span,
            );
            msg.with_help(format!(
                "write `comptime {call_text}` to compute it while compiling; that makes compilation take longer \
                 (it ran {:.1} ms before the automatic folding limit stopped it)",
                micros as f64 / 1000.0
            ));
            self.emit_message(&file, &text, &msg);
        }
    }

    /// Show `msg` against const `c`'s source.
    fn emit_const_message(&mut self, c: &crate::codegen::ComptimeConst, msg: &Message, entry_src: Option<(&Path, &str)>) {
        let source = c.file.as_deref().and_then(|file| {
            let text = match entry_src {
                Some((p, src)) if p == file => Some(src.to_string()),
                _ => self.overlays.get(file).cloned().or_else(|| std::fs::read_to_string(file).ok()),
            }?;
            Some((file.to_path_buf(), text))
        });
        match source {
            Some((file, text)) => self.emit_message(&file, &text, msg),
            None if matches!(msg.kind(), reporting::MessageKind::ERROR) => self.emit_spanless_error(ErrorCode::ConstNotComputable, msg.message().to_string()),
            None => {}
        }
    }

    /// Compile a single source file in-memory and return the
    /// resulting code, resolving `use` and `mod`
    /// declarations by reading the referenced files from disk.
    ///
    /// Multi-file entry point: discovers and compiles the module graph from disk.
    pub fn compile_src_from_file(&mut self, file: &str) -> Result<Vec<u64>, CompileFail> {
        let _capture = self.comptime_capture();
        let entry = PathBuf::from(file);
        self.reset_session();
        self.entry_file = Some(entry.clone());
        // `coil verify`'s proof of this file, while it still matches; never
        // while verifying, which makes the proof.
        let proof = (!crate::verify::capture_active()).then(|| crate::verify::proof::Proof::load(&entry)).flatten();
        let _proof = crate::verify::proof::ProofScope::set(proof);
        self.begin_compile_opt_stats();
        self.enqueue_file(entry);

        // Discovery + dependency-ordered compile (see `compile`).
        self.discover_all();
        let entry = self.entry_file.clone().unwrap_or_default();
        let errors = self.choose_program_memory(&entry);
        if !errors.is_empty() {
            for (path, message) in errors {
                self.emit_located(&path.to_string_lossy(), message);
            }
            self.failed = true;
            return Err(CompileFail);
        }
        self.expand_user_macros();
        self.compile_discovered_modules();
        // Every module is compiled, foreign clones included: nothing past
        // this reads a tree or a module's kept context, and finalize peaks
        // on top of them.
        self.ast_cache.release_asts();
        if let Some(compiler) = self.compiler.get_mut() {
            compiler.release_module_ctxs();
        }
        release_free_heap();

        if self.failed || self.had_errors() || !self.check_capabilities() {
            return Err(CompileFail);
        }

        // Link every module's bodies once: tree-shake and resolve labels.
        self.step(CompileStep::Link);
        let hooks = std::mem::take(&mut self.allocator_hooks);
        self.strategy_overrides = hooks.iter().map(|(name, _)| *name).collect();
        if let Err(text) = self.compiler_lazy_mut().install_allocator_hooks(&hooks) {
            self.emit_spanless_error(ErrorCode::MemoryStrategy, text);
            return Err(CompileFail);
        }
        self.compiler_lazy_mut().finalize_bodies();
        if !self.check_no_alloc() {
            return Err(CompileFail);
        }
        self.compute_consts(None);

        // Warnings are kept for callers to inspect; only hard errors fail.
        if self.had_errors() {
            return Err(CompileFail);
        }

        Ok(self.compiler_lazy_mut().constants().to_vec())
    }

    /// Compile a source entry in-memory for `coil dissect` and `coil debug`
    /// (never writes an archive).
    #[cfg(any(test, feature = "dissect"))]
    pub fn compile_dissect(&mut self, file: &str) -> Result<crate::DissectArtifacts, CompileFail> {
        self.compile_src_from_file(file)?;
        Ok(self.dissect_artifacts())
    }

    /// The functions, strings, debug and type tables of the last compile,
    /// for `coil dissect` and `coil debug`. The listing interleaves source
    /// whatever `-g` an archive would keep.
    #[cfg(any(test, feature = "dissect"))]
    pub fn dissect_artifacts(&mut self) -> crate::DissectArtifacts {
        let functions = self.compiler_lazy_mut().function_symbols();
        let debug = self.program_debug_full();
        let (classes, enums) = self.compiler_lazy().debug_type_tables();
        crate::DissectArtifacts {
            strings: self.compiler_lazy_mut().strings().to_vec(),
            functions,
            debug,
            classes,
            enums,
        }
    }

    /// Harness test cases from the last compile (`description`, entry id).
    pub fn test_cases(&self) -> &[(String, u32)] {
        self.compiler_lazy().test_cases()
    }

    /// When true, `test("…")` blocks and `#[test]` functions are compiled and
    /// registered for the harness. Default is false (production builds).
    pub fn set_include_tests(&mut self, include: bool) {
        self.include_tests = include;
        self.compiler_lazy_mut().set_include_tests(include);
    }

    /// With [`Self::set_include_tests`]: a body per test case,
    /// [`crate::TEST_CASE_WRAPPER`]`<n>`, that runs it as a program's `main`
    /// and prints how it ended (`coil test`).
    pub fn set_test_wrappers(&mut self, on: bool) {
        self.test_wrappers = on;
        self.compiler_lazy_mut().set_test_wrappers(on);
    }

    /// Generate a test case per function of the entry file that has
    /// contracts, calling it `runs` times with arbitrary arguments (0: none).
    /// Only with [`Self::set_include_tests`].
    pub fn set_contract_runs(&mut self, runs: u32) {
        self.contract_runs = runs;
    }

    /// Modules of the last compile, besides the entry, with functions that
    /// would get contract tests (`set_contract_runs`) if compiled as the entry.
    pub fn contract_sources(&self) -> &[PathBuf] {
        &self.contract_sources
    }

    pub fn include_tests(&self) -> bool {
        self.include_tests
    }

    /// Coverage compiles: keep (do not tree-shake) every function whose body
    /// lies in a source file `filter` accepts, called or not, so it can be
    /// reported as uncovered. `filter` gets the path as recorded in
    /// `ProgramDebug::source_files`.
    pub fn set_keep_fns_in(&mut self, filter: Option<KeepFnFilter>) {
        self.keep_fns_in = filter.clone();
        self.compiler_lazy_mut().set_keep_fns_in(filter);
    }

    /// Disable automatic fork-join of pure recursive calls and counted loops.
    pub fn set_auto_par(&mut self, on: bool) {
        self.auto_par = on;
        if self.compiler.get().is_some() {
            self.compiler_lazy_mut().set_auto_par(on);
        }
    }

    /// Fork a counted loop past `cap` trips however light its body, which
    /// the cost model wants many more of (tests of the chunk worker on
    /// small loops).
    pub fn set_par_loop_grain_cap(&mut self, cap: Option<i64>) {
        self.par_loop_grain_cap = cap;
        if self.compiler.get().is_some() {
            self.compiler_lazy_mut().set_par_loop_grain_cap(cap);
        }
    }

    /// Typed inlining of HIR bodies. Tests that pin a callee's own code
    /// shape (its MIR tier, its `CALL`) turn it off.
    pub fn set_hir_inline(&mut self, on: bool) {
        self.hir_inline = Some(on);
        if self.compiler.get().is_some() {
            self.compiler_lazy_mut().set_hir_inline(on);
        }
    }

    /// Turn computing pure calls with constant arguments at compile time
    /// off (or back on, at `-O2` and above). Tests of what such a call
    /// compiles to turn it off. `--fold-calls on|off` calls this.
    pub fn set_call_fold(&mut self, on: bool) {
        self.call_fold = on;
    }

    /// Emit the early frees (`--early-free on`) or not (`off`) whatever
    /// the opt level.
    pub fn set_early_free(&mut self, on: bool) {
        self.early_free = Some(on);
        if self.compiler.get().is_some() {
            self.compiler_lazy_mut().set_early_free(on);
        }
    }

    /// Compile the program for `memory` (`--memory`): the bodies this
    /// thread's capture hands over ([`crate::mir::take_native_capture`]) get
    /// the ownership events its capabilities ask for, and the archive
    /// records it for the runtime.
    pub fn set_memory(&mut self, memory: common::MemoryStrategy) {
        self.memory_flag = Some(memory.name().to_owned());
        self.use_memory(memory);
    }

    /// A CLI name is resolved only after the program's modules are known.
    pub fn set_memory_name(&mut self, name: impl Into<String>) {
        let name = name.into();
        if let Ok(memory) = crate::strategy::builtin(&name) {
            self.set_memory(memory);
        } else {
            self.memory_flag = Some(name);
        }
    }

    /// Compile for `memory` from here on, as the flag or the program chose.
    fn use_memory(&mut self, memory: common::MemoryStrategy) {
        self.memory = memory;
        crate::mir::set_native_memory(memory);
        if let Some(on) = self.early_free_setting()
            && self.compiler.get().is_some()
        {
            self.compiler_lazy_mut().set_early_free(on);
        }
    }

    /// The early frees `--early-free` asks for; with none asked, a strategy
    /// that counts nothing turns them on at every level: a scope's end is
    /// then the only place a `drop` runs.
    fn early_free_setting(&self) -> Option<bool> {
        self.early_free.or((!crate::bootstrap_memory_capabilities(self.memory).counts).then_some(true))
    }

    /// The strategy [`Self::set_memory`] set (counting by default).
    pub fn memory(&self) -> common::MemoryStrategy {
        self.memory
    }

    /// The selected user strategy's qualified type and registration key.
    pub fn registered_strategy(&self) -> Option<&(String, String)> {
        self.registered_strategy.as_ref()
    }

    /// The hooks the program's strategy replaced.
    pub fn strategy_overrides(&self) -> &[&'static str] {
        &self.strategy_overrides
    }

    pub fn memory_options(&self) -> common::MemoryOptions {
        self.memory_options
    }

    pub fn set_opt_level(&mut self, level: crate::OptLevel) {
        self.opt_level = level;
        if self.compiler.get().is_some() {
            let dbg = self.debugger_attached;
            self.compiler_lazy_mut().set_opt_level(level);
            self.compiler_lazy_mut().set_debugger_attached(dbg);
        }
    }

    /// Cap the typed-inlining cost; 0 keeps every direct `CALL`. Tests that pin
    /// the two-slot `CALL` ABI use it, since small leaf callees inline.
    pub fn set_inline_max_cost(&mut self, cost: usize) {
        let opts = &mut self.compiler_lazy_mut().inline_cost;
        opts.max_inline_cost = cost;
        opts.max_cross_module_inline_cost = opts.max_cross_module_inline_cost.min(cost);
    }

    /// Mark a debugger-attached compile (I7). `coil debug` sets this.
    /// B8: does not disable MIR specialize; stops stay on reconstructed code.
    pub fn set_debugger_attached(&mut self, on: bool) {
        self.debugger_attached = on;
        if self.compiler.get().is_some() {
            let level = self.opt_level;
            self.compiler_lazy_mut().set_opt_level(level);
            self.compiler_lazy_mut().set_debugger_attached(on);
        }
    }

    pub fn debugger_attached(&self) -> bool {
        self.debugger_attached
    }

    /// Start a fresh `--opt-stats` window at each compile (COI-131). Off
    /// by default.
    pub fn set_collect_opt_stats(&mut self, on: bool) {
        self.collect_opt_stats = on;
    }

    /// Which contract clauses become runtime checks. Unset, `-O0` / `-O1` /
    /// `-Og` check everything and `-O2` and above only `requires`.
    pub fn set_contracts(&mut self, level: crate::ContractLevel) {
        self.contracts = Some(level);
    }

    pub fn contracts(&self) -> crate::ContractLevel {
        self.contracts.unwrap_or(match self.opt_level {
            crate::OptLevel::None | crate::OptLevel::Basic => crate::ContractLevel::All,
            _ => crate::ContractLevel::Requires,
        })
    }

    fn begin_compile_opt_stats(&mut self) {
        crate::hir::set_contract_level(self.contracts());
        if self.collect_opt_stats {
            crate::opt::begin_opt_stats();
        }
    }

    pub fn opt_level(&self) -> crate::OptLevel {
        self.opt_level
    }

    pub fn constants(&self) -> &[u64] {
        self.compiler_lazy().constants()
    }

    pub fn strings(&self) -> &[String] {
        self.compiler_lazy().strings()
    }

    pub fn static_slot_count(&self) -> u32 {
        self.compiler_lazy().static_slot_count()
    }

    /// What runs before `main`.
    pub fn startup(&self) -> Vec<common::StartupOp> {
        self.compiler_lazy().startup().to_vec()
    }

    pub fn main_offset(&self) -> Option<u32> {
        self.compiler_lazy().main_offset()
    }

    /// The `.ccoil` archive of the program just compiled to `constants`, its
    /// debug tables at [`Self::debug_level`]. `native_mir` makes the MIR
    /// section from the full debug tables (body ids by name); empty for
    /// none.
    /// The program as an archive, with the native MIR section
    /// `native_mir` makes from the debug tables (it encodes their
    /// `inline_scopes`, which the `-g` level keeps or drops as the rest).
    pub fn archive(&self, constants: Vec<u64>, native_mir: impl FnOnce(&ProgramDebug) -> Vec<u8>) -> common::ArchivedProgram {
        let mut debug = self.program_debug_full();
        if self.debug_level() == common::DebugLevel::None {
            debug.inline_scopes.clear();
        }
        let mut program = common::ArchivedProgram {
            version: common::ARCHIVE_VERSION,
            static_slot_count: self.static_slot_count(),
            constants,
            strings: self.strings().to_vec(),
            source_files: Vec::new(),
            debug_locs: Vec::new(),
            fn_symbols: Vec::new(),
            struct_layouts: self.archived_struct_layouts(),
            class_word_kinds: self.class_word_kinds(),
            static_word_kinds: self.static_word_kinds(),
            debug_lines: Vec::new(),
            native_mir: native_mir(&debug),
            startup: self.startup(),
            main: self.main_offset(),
            exports: self.exports().iter().filter_map(common::ArchivedExport::new).collect(),
            fn_locals: Vec::new(),
            memory: self.memory.code(),
            memory_options: self.memory_options,
            strategy_type: self.registered_strategy.as_ref().map(|(ty, _)| ty.clone()).unwrap_or_else(|| format!("mem::{}", self.memory.type_name())),
            host_code: Vec::new(),
            externs: self.extern_symbols(),
            strategy_hooks: self.strategy_overrides.iter().map(|h| h.to_string()).collect(),
        };
        program.set_debug(debug, self.debug_level());
        program
    }

    /// `-g` level: the one set, else `-g1` at `-Os` and `-g2` otherwise. An
    /// engine that runs MIR finds a panic's location by its byte span
    /// (`Locator::native_site_location`), so there `-g1` keeps the spans
    /// too; `-g0` stays bare.
    pub fn debug_level(&self) -> common::DebugLevel {
        let level = self.debug_level.unwrap_or(match self.opt_level {
            crate::OptLevel::Size => common::DebugLevel::Lines,
            _ => common::DebugLevel::Full,
        });
        match level {
            common::DebugLevel::Lines if self.runs_mir => common::DebugLevel::Full,
            level => level,
        }
    }

    /// Compute with `host` while compiling, or (`None`) compute nothing.
    pub fn set_macro_host(&mut self, host: Option<std::sync::Arc<dyn crate::macros::MacroHost>>) {
        self.macro_host = host;
    }

    /// The program runs on an engine that runs MIR, or an archive carries
    /// MIR for one: see [`Self::debug_level`].
    pub fn set_runs_mir(&mut self) {
        self.runs_mir = true;
    }

    pub fn set_debug_level(&mut self, level: common::DebugLevel) {
        self.debug_level = Some(level);
    }

    /// Debug info at [`Self::debug_level`] (what archives and runs keep).
    pub fn program_debug(&self) -> ProgramDebug {
        self.program_debug_full().with_level(self.debug_level())
    }

    /// Every location the compiler recorded, dense, whatever the `-g` level.
    pub fn program_debug_full(&self) -> ProgramDebug {
        let mut debug = ProgramDebug {
            source_files: self.compiler_lazy().source_files_list(),
            debug_locs: self.compiler_lazy().debug_locs().to_vec(),
            fn_symbols: self.compiler_lazy().fn_debug_symbols(),
            debug_lines: Vec::new(),
            inline_scopes: self.compiler_lazy().inline_scopes(),
            fn_locals: self.compiler_lazy().fn_debug_locals(),
        };
        // A panic site looks its location up as the MIR has it, so the
        // table stays keyed by that; its lines are the remapped ones.
        let keys = debug.debug_locs.clone();
        self.remap_generated_debug_locs(&mut debug);
        // Lines are resolved now, while the sources exist, so archives and
        // packaged binaries never read them back (#580).
        debug.resolve_lines(|file| {
            let path = Path::new(file);
            self.overlays
                .get(path)
                .cloned()
                .or_else(|| std::fs::read_to_string(path).ok())
        });
        debug.debug_locs = keys;
        debug
    }

    /// Generated snippets live past the original file; map their locs to the
    /// `#[derive]` / `name!(…)` site so the debugger reads real source.
    fn remap_generated_debug_locs(&self, debug: &mut ProgramDebug) {
        if self.generated_ranges.is_empty() {
            return;
        }
        // The generated ranges by the 4 KiB pages of bytes they cover, each
        // list in `generated_ranges` order: a byte's page lists every
        // range that holds it.
        const PAGE: u32 = 12;
        let mut by_page: HashMap<usize, Vec<usize>> = HashMap::default();
        for (i, g) in self.generated_ranges.iter().enumerate() {
            if g.range.is_empty() {
                continue;
            }
            for page in (g.range.start >> PAGE)..=((g.range.end - 1) >> PAGE) {
                by_page.entry(page).or_default().push(i);
            }
        }
        let holding = |byte: usize| {
            by_page
                .get(&(byte >> PAGE))
                .into_iter()
                .flatten()
                .map(|&i| &self.generated_ranges[i])
                .filter(move |g| g.range.contains(&byte))
        };
        for loc in &mut debug.debug_locs {
            if !loc.is_known() {
                continue;
            }
            let Some(stored) = debug.source_files.get(loc.file as usize) else {
                continue;
            };
            let mut range = loc.start_byte as usize..(loc.end_byte as usize).max(loc.start_byte as usize);
            // Code a macro copied unchanged maps back to where it was
            // written; the rest to the macro's site.
            loop {
                let byte = range.start;
                let Some(g) = holding(byte)
                    .find(|g| source_file_matches_generated(stored, &g.file))
                    .or_else(|| holding(byte).next())
                else {
                    break;
                };
                if let Some(r) = g.translate(&range) {
                    range = r;
                    continue;
                }
                range = g.site.start..g.site.end.max(g.site.start + 1);
                break;
            }
            loc.start_byte = range.start as u32;
            loc.end_byte = range.end as u32;
        }
    }

    /// Per-class field word kinds from the checked program (archive minor 24).
    pub fn static_word_kinds(&self) -> Vec<u8> {
        self.compiler_lazy().checker().static_word_kinds()
    }

    pub fn class_word_kinds(&self) -> Vec<common::ClassWordKinds> {
        self.compiler_lazy().checker().class_word_kinds()
    }

    pub fn debug_locs(&self) -> &[common::DebugLoc] {
        self.compiler_lazy().debug_locs()
    }

    #[cfg(any(test, feature = "dissect"))]
    pub fn fn_debug_locals(&self) -> Vec<(String, Vec<(String, u32)>)> {
        self.compiler_lazy()
            .function_symbols()
            .into_iter()
            .map(|s| (s.name, s.locals))
            .collect()
    }


}

/// Hand the allocator's free pages back to the OS. glibc keeps a phase's
/// freed small blocks mapped, so the next phase's peak would stack on them.
pub(crate) fn release_free_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: glibc's `malloc_trim` only releases free memory.
        unsafe {
            malloc_trim(0);
        }
    }
}

fn source_file_matches_generated(stored: &str, generated: &std::path::Path) -> bool {
    let stored = std::path::Path::new(stored);
    stored == generated
        || stored.file_name() == generated.file_name()
        || generated.ends_with(stored)
        || stored.ends_with(generated)
}

/// Counts what reaches `inner`, for [`Pipeline::diagnostics_emitted`].
struct CountedSink {
    inner: Box<dyn DiagnosticSink>,
    emitted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl DiagnosticSink for CountedSink {
    fn emit(&mut self, diag: Diagnostic) {
        self.emitted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.emit(diag);
    }

    fn register_source(&mut self, path: &Path, text: &str) -> SourceId {
        self.inner.register_source(path, text)
    }

    fn finish(&mut self) -> std::io::Result<()> {
        self.inner.finish()
    }

    fn had_errors(&self) -> bool {
        self.inner.had_errors()
    }
}

/// `C` of `module::C`.
fn short_name(fqn: &str) -> &str {
    fqn.rsplit("::").next().unwrap_or(fqn)
}

/// The result cache's view of one `compute_consts` request.
#[derive(Default)]
struct ConstCache {
    dir: Option<PathBuf>,
    /// Each const's entry key, when it is cached.
    keys: Vec<Option<String>>,
    /// The cached value a recomputed const had (`--comptime-refresh`).
    old: Vec<Option<common::HeapSnapshot>>,
    /// This program's type keys by id, their ids by key, class field counts.
    types: Option<HashMap<u32, String>>,
    ids: HashMap<String, u32>,
    fields: HashMap<u32, usize>,
}

impl ConstCache {
    /// `entry`'s value with this program's type ids, in static `slot`.
    fn snapshot(&self, entry: &crate::comptime_cache::Entry, slot: u32) -> Option<common::HeapSnapshot> {
        let crate::comptime_cache::Value::Snapshot { types, words } = &entry.value else { return None };
        let mut snapshot = common::HeapSnapshot::decode(words).ok()?;
        if snapshot.statics.len() != 1 || !crate::comptime_cache::remap(&mut snapshot, types, &self.ids, &self.fields) {
            return None;
        }
        snapshot.statics[0].0 = slot;
        Some(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use reporting::{ErrorCode, Message, MessageKind, ReportConfig, ReportFormat};

    
    use super::Pipeline;

    #[test]
    fn builtin_selection_rechecks_nofree_for_the_program() {
        use crate::strategy::BUILTIN_CHOICE;
        use common::MemoryStrategy::NoFree;
        let mut pipeline = Pipeline::new();
        BUILTIN_CHOICE.set(None);
        pipeline.set_memory_name("none");
        assert_eq!(BUILTIN_CHOICE.take(), Some(NoFree));
        // The final program choice must still consult the Coil-derived
        // profiles after imports and registered strategies are known.
        assert!(pipeline.choose_program_memory(std::path::Path::new("main.coil")).is_empty());
        assert_eq!(BUILTIN_CHOICE.take(), Some(NoFree));
        assert_eq!(pipeline.memory(), NoFree);
    }

    /// Coverage compiles keep never-called functions from accepted files;
    /// the default tree-shake drops them.
    #[test]
    fn keep_fns_in_roots_unused_functions() {
        let src = "fn unused(int x) -> int {\n    return x * 3;\n}\n\nfn main() {\n    let _ = 1;\n}\n";
        let dir = std::env::temp_dir().join(format!("coil_keep_fns_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("keep.coil");
        std::fs::write(&file, src).unwrap();
        let symbols = |keep: Option<crate::KeepFnFilter>| {
            let mut p = Pipeline::new();
            p.set_keep_fns_in(keep);
            p.compile_src_from_file(file.to_str().unwrap()).expect("compiles");
            p.program_debug()
                .fn_symbols
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>()
        };
        assert!(!symbols(None).iter().any(|n| n.ends_with("unused")));
        let kept = symbols(Some(Arc::new(|path: &str| path.ends_with("keep.coil"))));
        assert!(kept.iter().any(|n| n.ends_with("unused")), "{kept:?}");
        let other = symbols(Some(Arc::new(|path: &str| path.ends_with("other.coil"))));
        assert!(!other.iter().any(|n| n.ends_with("unused")), "{other:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A coverage compile does not keep a never-called body direct MIR
    /// cannot lower (the shared `Eq for Box<T: Eq>` `ne`, which a clone
    /// stands in for, as for `#[derive(Eq)]`): kept, the compile panicked
    /// with a stack-lowered body (#1192).
    #[test]
    fn keep_fns_in_skips_unlowered_shared_bodies() {
        let src = "class Box<T> {\n    pub item: T,\n}\n\nimpl Eq for Box<T: Eq> {\n    fn eq(Box<T> a, Box<T> b) -> bool {\n        return a.item == b.item;\n    }\n\n    fn ne(Box<T> a, Box<T> b) -> bool {\n        return !(a == b);\n    }\n}\n\nfn main() {\n    let a = new Box(1);\n    let b = new Box(2);\n    let c = a != b;\n}\n";
        let dir = std::env::temp_dir().join(format!("coil_keep_shared_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("keep_shared.coil");
        std::fs::write(&file, src).unwrap();
        let mut p = Pipeline::new();
        p.set_keep_fns_in(Some(Arc::new(|path: &str| path.ends_with("keep_shared.coil"))));
        let compiled = p.compile_src_from_file(file.to_str().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(compiled.is_ok(), "{:?}", compiled.err());
    }

    /// Cloneable in-memory writer so tests can inspect sink output.
    #[derive(Clone, Default)]
    struct SharedBuf {
        inner: Arc<Mutex<Vec<u8>>>,
    }

    impl SharedBuf {
        fn new() -> Self {
            Self::default()
        }

        fn into_string(self) -> String {
            String::from_utf8_lossy(&self.inner.lock().unwrap()).into_owned()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.inner.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn with_reporter_emits_message_to_pretty_sink() {
        let shared = SharedBuf::new();
        let mut pipeline =
            Pipeline::with_reporter(ReportConfig::default(), Box::new(shared.clone()));

        // Type mismatch on assignment, should surface via the pretty sink.
        let src = r#"
fn main() {
    let x = 1;
    x = "hi";
}
"#;
        let result = pipeline.compile_src(src);
        assert!(result.is_err());
        pipeline.finish_reporting().unwrap();

        let out = shared.into_string();
        assert!(
            out.contains("Type mismatch") || out.contains("E0102"),
            "expected type-mismatch diagnostic in sink output, got: {out:?}"
        );
        // Also exercise the E01xx family path with an unknown function.
        let shared2 = SharedBuf::new();
        let mut pipeline2 =
            Pipeline::with_reporter(ReportConfig::default(), Box::new(shared2.clone()));
        let _ = pipeline2.compile_src("fn main() { nope(); }");
        pipeline2.finish_reporting().unwrap();
        let out2 = shared2.into_string();
        assert!(
            out2.contains("E0101") || out2.contains("Cannot find function"),
            "expected E0101 / unknown-function diagnostic, got: {out2:?}"
        );
        assert!(pipeline.had_errors());
        assert!(pipeline2.had_errors());
    }

    #[test]
    fn emit_spanless_error_records_error() {
        let shared = SharedBuf::new();
        let mut pipeline =
            Pipeline::with_reporter(ReportConfig::default(), Box::new(shared.clone()));
        pipeline.emit_spanless_error(ErrorCode::IoError, "failed to open archive");
        assert!(pipeline.had_errors());
        pipeline.finish_reporting().unwrap();

        let out = shared.into_string();
        assert!(out.contains("failed to open archive"));
        assert!(out.contains("E0900") || out.contains("error"));
    }

    #[test]
    fn message_kind_still_distinguishes_error_and_warning() {
        let err = Message::error(ErrorCode::TypeMismatch, "boom".into(), 0..1);
        let warn = Message::warn(ErrorCode::UnknownValue, "unused".into(), 0..1);
        assert_eq!(*err.kind(), MessageKind::ERROR);
        assert_eq!(*warn.kind(), MessageKind::WARNING);
    }

    #[test]
    fn create_sink_sarif_round_trip() {
        let shared = SharedBuf::new();
        let config = ReportConfig::new(ReportFormat::Sarif);
        let mut pipeline = Pipeline::with_reporter(config, Box::new(shared.clone()));

        // Unknown value → E0100.
        let src = r#"use io::{stdout, write};
use string::{format, to_bytes};
fn main() { write(stdout(), to_bytes(format("%i", missing))); }"#;
        let _ = pipeline.compile_src(src);
        pipeline.finish_reporting().unwrap();

        let out = shared.into_string();
        assert!(
            out.contains("E0100") || out.contains(r#""ruleId":"E0100"#),
            "expected SARIF ruleId E0100, got: {out:?}"
        );
        assert!(pipeline.had_errors());
    }

    #[test]
    fn dynamic_recursion_compiles() {
        let mut pipeline = Pipeline::new();
        let compiled = pipeline.compile_src(
            r#"
fn noise() -> int { return 10; }
fn fib(int n) -> int {
    if n <= 2 { return 1; }
    return fib(n - 1) + fib(n - 2);
}
fn main() {
    let x = fib(noise());
    return;
}
"#,
        );
        assert!(compiled.is_ok(), "{:?}", compiled.err());
        assert!(!pipeline.had_errors());
    }

    /// `Pipeline::with_reporter` must not pay for `Compiler::default`, that is
    /// the whole point of the OnceCell (run-path startup).
    #[test]
    fn construction_defers_compiler_until_first_use() {
        let pipeline = Pipeline::with_reporter(ReportConfig::default(), Box::new(std::io::sink()));
        assert!(
            pipeline.compiler.get().is_none(),
            "compiler must stay uninitialized after construction"
        );
        assert!(
            !pipeline.pending_native_ids.is_empty(),
            "standard HostInvoke ids must be buffered for later replay"
        );
        assert_eq!(
            pipeline.pending_native_ids.len(),
            common::HOST_NATIVES.len(),
            "buffered ids must line up 1:1 with the host catalog"
        );
    }

    /// Buffered standard-native ids must land in the typechecker map when the
    /// compiler is first built, otherwise HostInvoke fn_ids drift from the runtime.
    #[test]
    fn first_compiler_access_replays_pending_native_ids() {
        let pipeline = Pipeline::with_reporter(ReportConfig::default(), Box::new(std::io::sink()));
        let pending = pipeline.pending_native_ids.clone();
        assert!(!pending.is_empty());

        let compiler = pipeline.compiler();
        for (name, id) in &pending {
            assert_eq!(
                compiler.native_id(name),
                Some(*id),
                "native `{name}` must keep HostInvoke id {id} after lazy init"
            );
        }
        assert_eq!(
            compiler.native_id("stdout"),
            pending
                .iter()
                .find(|(n, _)| n == "stdout")
                .map(|(_, id)| *id)
        );
        assert_eq!(
            compiler.native_id("write"),
            pending
                .iter()
                .find(|(n, _)| n == "write")
                .map(|(_, id)| *id)
        );
    }

    /// The compiler's lazy init replays the pending standard ids, so HostInvoke
    /// codegen sees them.
    #[test]
    fn compiler_init_replays_standard_ids() {
        let pipeline =
            Pipeline::with_reporter(ReportConfig::default(), Box::new(std::io::sink()));
        assert!(pipeline.compiler.get().is_none());
        let stdout_id = pipeline
            .pending_native_ids
            .iter()
            .find(|(n, _)| n == "stdout")
            .map(|(_, id)| *id)
            .expect("stdout native buffered at construction");

        assert_eq!(pipeline.compiler().native_id("stdout"), Some(stdout_id));
        assert!(pipeline.compiler.get().is_some());
    }

    #[test]
    fn compile_src_succeeds_at_every_opt_level() {
        use crate::OptLevel;
        let src = r#"
fn add(int a, int b) -> int { return a + b; }
fn main() { add(1, 2); }
"#;
        for level in [
            OptLevel::None,
            OptLevel::Basic,
            OptLevel::Standard,
            OptLevel::Aggressive,
            OptLevel::Size,
        ] {
            let mut pipeline = Pipeline::new();
            pipeline.set_opt_level(level);
            assert_eq!(pipeline.opt_level(), level);
            pipeline
                .compile_src(src)
                .unwrap_or_else(|_| panic!("{level:?} should compile"));
        }
    }

    #[test]
    fn compile_src_collects_opt_stats_and_inlines() {
        let src = r#"
fn add(int a, int b) -> int { return a + b; }
fn main() { add(1, 2); }
"#;
        let mut pipeline = Pipeline::new();
        pipeline.set_collect_opt_stats(true);
        pipeline.compile_src(src).expect("compile");
        let stats = crate::last_opt_stats();
        assert!(stats.hir_inlined >= 1, "tiny add should inline; stats={stats:?}");
        let json = stats.format_json();
        assert!(json.contains("\"hir_inlined\""));
    }

    #[test]
    fn opt_stats_count_every_lowered_body() {
        let src = r#"
fn sum(int n) -> int {
    let s = 0;
    let i = 0;
    while i < n {
        s = s + i * 3;
        i = i + 1;
    }
    return s;
}
fn main() { sum(10); }
"#;
        let mut pipeline = Pipeline::new();
        pipeline.set_collect_opt_stats(true);
        pipeline.compile_src(src).expect("compile");
        let stats = crate::last_opt_stats();
        assert!(stats.hir_lowered >= 2, "main and sum are both counted; stats={stats:?}");
        assert!(stats.format_text().contains("hir:"));
    }

    fn temp_hy(name: &str, src: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("coil_b4_{name}_{pid}_{nanos}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("main.coil");
        std::fs::write(&file, src).expect("write");
        (dir, file)
    }

    fn typecheck_errors(file: &std::path::Path) -> Vec<String> {
        let mut pipeline = Pipeline::new();
        let results = pipeline.typecheck_project(file);
        assert!(
            results.iter().any(|(p, _)| p == file),
            "typecheck_project must return the entry file, got {results:?}"
        );
        results
            .into_iter()
            .flat_map(|(_, msgs)| msgs)
            .filter(|m| *m.kind() == MessageKind::ERROR)
            .map(|m| m.message().to_string())
            .collect()
    }

    /// Compile-time FFI via `extern "lib"` is visible to typecheck.
    #[test]
    fn typecheck_project_sees_ffi() {
        let src = r#"
extern "plugin" {
    fn c_abs(int x) -> int;
}

fn main() {}
"#;
        let (_dir, file) = temp_hy("ffi", src);
        let mut pipeline = Pipeline::new();
        pipeline.grant_dload_allow("plugin");
        let results = pipeline.typecheck_project(&file);
        let errors: Vec<String> = results
            .into_iter()
            .flat_map(|(_, msgs)| {
                msgs.into_iter()
                    .filter(|m| *m.kind() == MessageKind::ERROR)
                    .map(|m| m.message().to_string())
            })
            .collect();
        assert!(
            errors.is_empty(),
            "extern signature should be visible to typecheck_project, got {errors:?}"
        );
    }

    /// FFI process-exec stays a typecheck gate; host calls such as
    /// `env::exit` are checked over reachable code after codegen.
    #[test]
    fn typecheck_project_denies_ungranted_ffi_exec() {
        let src = r#"
extern "plugin" {
    fn system() -> int;
}
fn main() {
    let _ = system();
}
"#;
        let (_dir, file) = temp_hy("ffi_exec", src);
        let errors = typecheck_errors(&file);
        assert!(
            errors.iter().any(|m| m.contains("--allow-ffi-exec")),
            "typecheck_project must error on ungranted FFI exec, got {errors:?}"
        );
    }

    /// Expand diagnostics fire on typecheck (orphan signature-only fn).
    #[test]
    fn typecheck_project_runs_attr_expand() {
        let src = "#[ffi(lib = \"c\")] fn foo() -> int { return 0; } fn main() {}";
        let (_dir, file) = temp_hy("expand", src);
        let errors = typecheck_errors(&file);
        assert!(
            errors.iter().any(|m| m.contains("`#[ffi]` is not supported")),
            "typecheck_project must reject #[ffi], got {errors:?}"
        );
    }
}

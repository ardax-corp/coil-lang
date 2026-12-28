//! Protocol-level tests: spawn `coil-lsp` and speak JSON-RPC over stdio.
//!
//! Unix-only: the tests build `file://` URIs from raw paths.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
    /// Notifications seen while waiting for responses.
    notifications: Vec<Value>,
}

impl Client {
    fn spawn(root: &Path) -> Self {
        Self::spawn_with(root, &[])
    }

    /// Spawn with command-line flags (`--root`, host grants).
    fn spawn_with(root: &Path, args: &[&str]) -> Self {
        let root_uri = format!("file://{}", root.display());
        Self::spawn_init(args, json!({ "rootUri": root_uri, "capabilities": {} }))
    }

    /// Spawn with `args` and send `initialize` with `params`.
    fn spawn_init(args: &[&str], params: Value) -> Self {
        Self::spawn_in(None, args, params)
    }

    /// [`Self::spawn_init`] in working directory `cwd`.
    fn spawn_in(cwd: Option<&Path>, args: &[&str], params: Value) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_coil-lsp"));
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let mut child = command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn coil-lsp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child,
            stdin,
            stdout,
            next_id: 0,
            notifications: Vec::new(),
        };
        client.request("initialize", params);
        client.notify("initialized", json!({}));
        client
    }

    fn send(&mut self, message: Value) {
        let body = message.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn read(&mut self) -> Value {
        let mut length = 0;
        loop {
            let mut line = String::new();
            self.stdout.read_line(&mut line).unwrap();
            let line = line.trim();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        self.stdout.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let message = self.read();
            if message.get("id") == Some(&json!(id)) {
                return message;
            }
            self.notifications.push(message);
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Messages of every `publishDiagnostics` seen so far for `uri`.
    /// Read until the server publishes diagnostics for `uri`; their messages.
    fn next_diagnostics(&mut self, uri: &str) -> Vec<String> {
        loop {
            let message = self.read();
            let is_match =
                message["method"] == "textDocument/publishDiagnostics" && message["params"]["uri"] == uri;
            self.notifications.push(message);
            if is_match {
                return self.diagnostics_for(uri).pop().expect("just read");
            }
        }
    }

    fn diagnostics_for(&self, uri: &str) -> Vec<Vec<String>> {
        self.notifications
            .iter()
            .filter(|n| n["method"] == "textDocument/publishDiagnostics" && n["params"]["uri"] == uri)
            .map(|n| {
                n["params"]["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|d| d["message"].as_str().unwrap().to_owned())
                    .collect()
            })
            .collect()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn project(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("coil-lsp-protocol-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, text) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    // macOS temp dirs are symlinks; the server reports canonical paths.
    dir.canonicalize().unwrap()
}

fn uri(path: &Path) -> String {
    format!("file://{}", path.display())
}

const CLASS_SOURCE: &str = "class P {\n    pub x: int,\n}\n\nimpl P {\n    pub fn get() -> int {\n        return self.x;\n    }\n}\n\nfn main() {\n    let p = new P(1);\n    let _ = p.get();\n}\n";

#[test]
fn unknown_request_gets_method_not_found() {
    let dir = project("unknown", &[("src/main.coil", CLASS_SOURCE)]);
    let mut client = Client::spawn(&dir);
    let reply = client.request(
        "textDocument/nonexistent",
        json!({ "textDocument": { "uri": uri(&dir.join("src/main.coil")) } }),
    );
    assert_eq!(reply["error"]["code"], json!(-32601), "reply={reply}");
    // The server is still alive and answering.
    let reply = client.request("shutdown", Value::Null);
    assert!(reply.get("error").is_none(), "reply={reply}");
}

#[test]
fn edits_do_not_produce_duplicate_decl_errors() {
    let dir = project("dupes", &[("src/main.coil", CLASS_SOURCE)]);
    let main = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    client.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": main, "languageId": "coil", "version": 1, "text": CLASS_SOURCE } }),
    );
    for version in 2..5 {
        let text = format!("{CLASS_SOURCE}{}", "\n".repeat(version));
        client.notify(
            "textDocument/didChange",
            json!({ "textDocument": { "uri": main, "version": version }, "contentChanges": [{ "text": text }] }),
        );
    }
    // A round-trip guarantees every notification above was processed.
    client.request("shutdown", Value::Null);
    let published = client.diagnostics_for(&main);
    assert!(!published.is_empty(), "no diagnostics published");
    for messages in published {
        assert!(messages.is_empty(), "unexpected diagnostics: {messages:?}");
    }
}

#[test]
fn imported_parse_error_is_reported_on_that_file() {
    let dir = project(
        "import-parse",
        &[
            ("src/main.coil", "use util::{helper};\n\nfn main() {\n    let _ = helper(1);\n}\n"),
            ("src/util.coil", "fn helper(int a) -> int {\n    return a +;\n}\n"),
        ],
    );
    let main = uri(&dir.join("src/main.coil"));
    let util = uri(&dir.join("src/util.coil"));
    let mut client = Client::spawn(&dir);
    let text = std::fs::read_to_string(dir.join("src/main.coil")).unwrap();
    client.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": main, "languageId": "coil", "version": 1, "text": text } }),
    );
    client.request("shutdown", Value::Null);
    let util_diags = client.diagnostics_for(&util);
    assert!(
        util_diags.iter().any(|messages| !messages.is_empty()),
        "util.coil parse error not published: {util_diags:?}"
    );
    // No cascade ("non-class type", unknown function) in the importer.
    for messages in client.diagnostics_for(&main) {
        assert!(messages.is_empty(), "cascade in main.coil: {messages:?}");
    }
}

/// #581: classes and enums of a `.deps/<pkg>/src` module resolve. The
/// dependency file sits under both `.` and `.deps/shapes/src`; its
/// namespace must come from the innermost root (`shapes`).
#[test]
fn dependency_classes_and_enums_resolve() {
    let shapes = "class Box {\n    pub w: int,\n}\n\nimpl Box {\n    pub static fn make(int w) -> Box {\n        return new Box(w);\n    }\n\n    pub fn width() -> int {\n        return self.w;\n    }\n}\n\nenum Fault {\n    Bad { line: int },\n    Worse { line: int },\n}\n";
    let main = "use shapes::{Box, Fault};\n\nfn describe(Fault f) -> int {\n    return match f {\n        Fault::Bad { line } => line,\n        Fault::Worse { line } => line + 1,\n    };\n}\n\nfn main() {\n    let b = Box::make(3);\n    let _ = describe(Fault::Bad { line: b.width() });\n}\n";
    let dir = project(
        "dep-types",
        &[(".deps/shapes/src/shapes.coil", shapes), ("src/main.coil", main)],
    );
    let main_uri = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main_uri, main);
    client.request("shutdown", Value::Null);
    let published = client.diagnostics_for(&main_uri);
    assert!(!published.is_empty(), "no diagnostics published for main.coil");
    for messages in published {
        assert!(messages.is_empty(), "false diagnostics in main.coil: {messages:?}");
    }
}

/// #582: `--root` adds module search dirs and the grant flags reach the
/// checker, as for `coil compile`.
#[test]
fn command_line_roots_and_grants_reach_diagnostics() {
    let geo = "class Point {\n    pub x: int,\n}\n\nimpl Point {\n    pub static fn at(int x) -> Point {\n        return new Point(x);\n    }\n}\n";
    // FFI process-exec is gated at typecheck, so the editor sees it; the
    // host-call gates (`env::exit`, …) run after codegen and do not.
    let main = "use geo::{Point};\n\nextern \"plugin\" {\n    fn system() -> int;\n}\n\nfn main() {\n    let p = Point::at(2);\n    let _ = system();\n    let _ = p.x;\n}\n";
    let dir = project("cli-roots", &[("vendor/geo.coil", geo), ("src/main.coil", main)]);
    let main_uri = uri(&dir.join("src/main.coil"));
    let last = |args: &[&str]| -> Vec<String> {
        let mut client = Client::spawn_with(&dir, args);
        open(&mut client, &main_uri, main);
        client.request("shutdown", Value::Null);
        client.diagnostics_for(&main_uri).pop().expect("diagnostics published")
    };

    let without = last(&[]);
    assert!(
        without.iter().any(|m| m.contains("Point")),
        "vendor/ is not a root by default: {without:?}"
    );
    assert!(
        without.iter().any(|m| m.contains("--allow-ffi-exec")),
        "ffi exec needs the grant: {without:?}"
    );

    let vendor = dir.join("vendor");
    let with = last(&["--root", vendor.to_str().unwrap(), "--allow-ffi-exec", "--allow-dload", "plugin"]);
    assert!(with.is_empty(), "false diagnostics with flags: {with:?}");
}

/// Compile-time IO in the editor comes from the result cache only
/// (comptime step 12): a macro that reads the environment shows its cached
/// output, and without one the diagnostic says to build the project.
#[test]
fn comptime_io_is_replayed_from_the_cache() {
    let provider = "use macro::{Expr, Code, lit};\nuse env::var;\n\nmacro env_text(Expr name) -> Code {\n    return lit(var(name.src()).ok() ?? \"\");\n}\n";
    let main = "use gen::{env_text};\n\nfn main() {\n    let n: int = env_text!(CT_VALUE).len();\n}\n";
    let dir = project("comptime-replay", &[("src/main.coil", main), ("src/gen.coil", provider)]);
    let main_uri = uri(&dir.join("src/main.coil"));
    let flags = ["--comptime-cache", "cache", "--comptime-env", "CT_VALUE"];
    let last = || -> Vec<String> {
        let params = json!({ "rootUri": uri(&dir), "capabilities": {} });
        let mut client = Client::spawn_in(Some(&dir), &flags, params);
        open(&mut client, &main_uri, main);
        client.request("shutdown", Value::Null);
        client.diagnostics_for(&main_uri).pop().expect("diagnostics published")
    };

    let cold = last();
    assert!(
        cold.iter().any(|m| m.contains("`CT_VALUE`") && m.contains("build the project")),
        "a miss says to build: {cold:?}"
    );

    let coil = Path::new(env!("CARGO_BIN_EXE_coil-lsp")).with_file_name(format!("coil{}", std::env::consts::EXE_SUFFIX));
    let built = Command::new(&coil)
        .current_dir(&dir)
        .env("CT_VALUE", "one")
        .env("XDG_CACHE_HOME", dir.join("user-cache"))
        .args(["compile", "-o", "main.ccoil"])
        .args(flags)
        .arg("src/main.coil")
        .output()
        .unwrap_or_else(|e| panic!("run {} (build `coil` too): {e}", coil.display()));
    assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    let warm = last();
    assert!(warm.is_empty(), "the cached output is used: {warm:?}");
}

/// `--workspace` names the project directory, so module roots resolve
/// against it whatever root the client sends (none, or a parent folder).
#[test]
fn workspace_flag_sets_the_project_directory() {
    let main = "use util::{helper};\n\nfn main() {\n    let _ = helper(1);\n}\n";
    let dir = project(
        "workspace-flag",
        &[("src/main.coil", main), ("src/util.coil", "fn helper(int a) -> int {\n    return a;\n}\n")],
    );
    let main_uri = uri(&dir.join("src/main.coil"));
    let parent_uri = uri(dir.parent().unwrap());
    for params in [
        json!({ "rootUri": null, "capabilities": {} }),
        json!({ "rootUri": parent_uri, "capabilities": {} }),
    ] {
        let mut client = Client::spawn_init(&["--workspace", dir.to_str().unwrap()], params.clone());
        open(&mut client, &main_uri, main);
        client.request("shutdown", Value::Null);
        let last = client.diagnostics_for(&main_uri).pop().expect("diagnostics published");
        assert!(last.is_empty(), "false diagnostics with {params}: {last:?}");
    }
}

/// #583: a reply already queued when stdin closes is still written, and
/// end of input is a clean exit. Exiting raced the writer thread before
/// (about 7% of runs lost the `initialize` result), so repeat.
#[test]
fn initialize_reply_survives_stdin_closing_at_once() {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "processId": null, "rootUri": null, "capabilities": {} },
    })
    .to_string();
    for run in 0..40 {
        let mut child = Command::new(env!("CARGO_BIN_EXE_coil-lsp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn coil-lsp");
        let mut stdin = child.stdin.take().unwrap();
        write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        drop(stdin);
        let output = child.wait_with_output().expect("wait");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("\"capabilities\""),
            "run {run}: initialize reply lost: {stdout:?}"
        );
        assert_eq!(output.status.code(), Some(0), "run {run}: EOF is a clean exit");
    }
}

fn open(client: &mut Client, uri: &str, text: &str) {
    client.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri, "languageId": "coil", "version": 1, "text": text } }),
    );
}

/// LSP position of the first `needle` in `text`, plus `delta` bytes.
fn position_of(text: &str, needle: &str, delta: usize) -> Value {
    let offset = text.find(needle).expect("needle") + delta;
    let line = text[..offset].matches('\n').count();
    let column = offset - text[..offset].rfind('\n').map_or(0, |i| i + 1);
    json!({ "line": line, "character": column })
}

#[test]
fn member_completion_lists_fields_and_methods() {
    let text = CLASS_SOURCE.replace("let _ = p.get();", "let _ = p.g");
    let dir = project("member-completion", &[("src/main.coil", &text)]);
    let main = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main, &text);
    let response = client.request(
        "textDocument/completion",
        json!({ "textDocument": { "uri": main }, "position": position_of(&text, "p.g", 3) }),
    );
    let labels: Vec<&str> = response["result"]
        .as_array()
        .expect("completion list")
        .iter()
        .map(|item| item["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["get"]);

    let empty = CLASS_SOURCE.replace("let _ = p.get();", "let _ = p.");
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": main, "version": 2 }, "contentChanges": [{ "text": empty }] }),
    );
    let response = client.request(
        "textDocument/completion",
        json!({ "textDocument": { "uri": main }, "position": position_of(&empty, "p.", 2) }),
    );
    let labels: Vec<&str> = response["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["x", "get"]);
}

#[test]
fn member_goto_definition_finds_method_and_field() {
    let dir = project("member-goto", &[("src/main.coil", CLASS_SOURCE)]);
    let main = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main, CLASS_SOURCE);
    let response = client.request(
        "textDocument/definition",
        json!({ "textDocument": { "uri": main }, "position": position_of(CLASS_SOURCE, "p.get", 3) }),
    );
    assert_eq!(
        response["result"][0]["range"]["start"],
        position_of(CLASS_SOURCE, "get() -> int", 0)
    );
    let response = client.request(
        "textDocument/definition",
        json!({ "textDocument": { "uri": main }, "position": position_of(CLASS_SOURCE, "self.x", 5) }),
    );
    assert_eq!(response["result"][0]["range"]["start"], position_of(CLASS_SOURCE, "x: int", 0));
}

#[test]
fn inlay_hints_show_let_types_and_parameter_names() {
    let text = "fn area(int width, int height) -> int {\n    return width * height;\n}\n\nfn main() {\n    let height = 3;\n    let a = area(2, height);\n    let _ = a;\n}\n";
    let dir = project("inlay", &[("src/main.coil", text)]);
    let main = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main, text);
    let response = client.request(
        "textDocument/inlayHint",
        json!({
            "textDocument": { "uri": main },
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 9, "character": 0 } },
        }),
    );
    let hints: Vec<(Value, &str)> = response["result"]
        .as_array()
        .expect("hint list")
        .iter()
        .map(|hint| (hint["position"].clone(), hint["label"].as_str().unwrap()))
        .collect();
    assert_eq!(
        hints,
        [
            (position_of(text, "height = 3", 6), ": int"),
            (position_of(text, "a = area", 1), ": int"),
            // `height` passed as `height` needs no hint.
            (position_of(text, "2, height", 0), "width:"),
        ]
    );
}

/// Code actions at `position` for the diagnostics last published on `uri`.
fn code_actions(client: &mut Client, uri: &str, position: Value) -> Vec<Value> {
    // Any round-trip collects the diagnostics published so far.
    client.request("coil/sync", Value::Null);
    let diagnostics = client
        .notifications
        .iter()
        .rev()
        .find(|n| n["method"] == "textDocument/publishDiagnostics" && n["params"]["uri"] == uri)
        .map(|n| n["params"]["diagnostics"].clone())
        .unwrap_or(json!([]));
    let response = client.request(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": uri },
            "range": { "start": position, "end": position },
            "context": { "diagnostics": diagnostics },
        }),
    );
    response["result"].as_array().expect("action list").clone()
}

/// The single edit of `action` on `uri`, applied to `text`.
fn apply_action(text: &str, uri: &str, action: &Value) -> String {
    let edits = action["edit"]["changes"][uri].as_array().expect("edits");
    assert_eq!(edits.len(), 1);
    let edit = &edits[0];
    let offset = |p: &Value| {
        let line = p["line"].as_u64().unwrap() as usize;
        let start: usize = text.split_inclusive('\n').take(line).map(str::len).sum();
        start + p["character"].as_u64().unwrap() as usize
    };
    let (start, end) = (offset(&edit["range"]["start"]), offset(&edit["range"]["end"]));
    format!("{}{}{}", &text[..start], edit["newText"].as_str().unwrap(), &text[end..])
}

#[test]
fn code_action_imports_unknown_function() {
    let main_text = "use util::{other};\n\nfn main() {\n    let _ = helper(1) + other();\n}\n";
    let dir = project(
        "action-import",
        &[
            ("src/main.coil", main_text),
            ("src/util.coil", "fn other() -> int {\n    return 2;\n}\n"),
            ("src/geo.coil", "fn helper(int a) -> int {\n    return a;\n}\n"),
        ],
    );
    let main = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main, main_text);
    let actions = code_actions(&mut client, &main, position_of(main_text, "helper", 0));
    let import = actions
        .iter()
        .find(|a| a["title"] == "Import `helper` from `geo`")
        .unwrap_or_else(|| panic!("no import action in {actions:?}"));
    assert_eq!(
        apply_action(main_text, &main, import),
        main_text.replace("{other};", "{other};\nuse geo::{helper};")
    );
}

#[test]
fn code_action_adds_default_arm_to_statement_match() {
    let text = "enum Color {\n    Red,\n    Green,\n}\n\nfn main() {\n    let c = Color::Red;\n    match c {\n        Color::Red => {},\n    };\n}\n";
    let dir = project("action-default", &[("src/main.coil", text)]);
    let main = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main, text);
    let actions = code_actions(&mut client, &main, position_of(text, "match c", 0));
    let fix = actions
        .iter()
        .find(|a| a["title"] == "Add `default =>` arm")
        .unwrap_or_else(|| panic!("no default-arm action in {actions:?}"));
    assert_eq!(
        apply_action(text, &main, fix),
        text.replace("{},\n    }", "{},\n        default => {},\n    }")
    );
}

#[test]
fn code_action_adds_inferred_type_annotation() {
    let text = "fn main() {\n    let total = 1 + 2;\n    let _ = total;\n}\n";
    let dir = project("action-annotate", &[("src/main.coil", text)]);
    let main = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main, text);
    let actions = code_actions(&mut client, &main, position_of(text, "total =", 2));
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert_eq!(actions[0]["title"], "Add type annotation `: int`");
    assert_eq!(apply_action(text, &main, &actions[0]), text.replace("total =", "total: int ="));
}

#[test]
fn code_action_makes_an_idiomatic_rewrite() {
    let text = "fn main() {\n    let n = 1;\n    n = n + 2;\n    #[allow(rewrites)] {\n        n = n + 3;\n    }\n    let _ = n;\n}\n";
    let dir = project("action-rewrite", &[("src/main.coil", text)]);
    let main = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main, text);
    let actions = code_actions(&mut client, &main, position_of(text, "n = n + 2", 0));
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert_eq!(actions[0]["title"], "Use a compound assignment");
    assert_eq!(apply_action(text, &main, &actions[0]), text.replace("n = n + 2;", "n += 2;"));
    let allowed = code_actions(&mut client, &main, position_of(text, "n = n + 3", 0));
    assert!(allowed.is_empty(), "{allowed:?}");
}

#[test]
fn incremental_edits_are_applied_and_rechecked() {
    let text = "fn main() {\n    let a: int = 1;\n    let _ = a;\n}\n";
    let dir = project("incremental", &[("src/main.coil", text)]);
    let main = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main, text);
    // `1` → `"one"`, one keystroke-sized change after another.
    let at = |character: u32| json!({ "line": 1, "character": character });
    let edits = [
        (at(17), at(18), "\""),
        (at(18), at(18), "one"),
        (at(21), at(21), "\""),
    ];
    for (version, (start, end, new_text)) in edits.into_iter().enumerate() {
        client.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": main, "version": version + 2 },
                "contentChanges": [{ "range": { "start": start, "end": end }, "text": new_text }],
            }),
        );
    }
    // Formatting reads only the text: answered at once, on the edited text.
    let response = client.request(
        "textDocument/formatting",
        json!({ "textDocument": { "uri": main }, "options": { "tabSize": 4, "insertSpaces": true } }),
    );
    assert_eq!(response["result"], json!([]), "the edited text is formatted");
    // The check runs once typing pauses, and publishes without a request.
    let last = client.next_diagnostics(&main);
    assert!(
        last.iter().any(|m| m.contains("int") && m.contains("string")),
        "expected a type mismatch, got {last:?}"
    );
}

#[test]
fn code_action_expands_macros_and_diagnostics_see_generated_code() {
    let provider = "use macro::{TypeDecl, Code};\n\nderive Answer(TypeDecl t) -> Code {\n    return quote items {\n        impl ${t.name} {\n            pub static fn answer() -> int {\n                return 42;\n            }\n        }\n    };\n}\n";
    let main_text = "use gen::{Answer};\n\n#[derive(Answer)]\nclass C {\n    pub x: int,\n}\n\nfn main() {\n    let _ = C::answer();\n}\n";
    let dir = project(
        "action-expand",
        &[("src/main.coil", main_text), ("src/gen.coil", provider)],
    );
    let main = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main, main_text);
    // The generated `answer()` typechecks: no diagnostics on main.
    client.request("coil/sync", Value::Null);
    let diagnostics = client
        .notifications
        .iter()
        .rev()
        .find(|n| n["method"] == "textDocument/publishDiagnostics" && n["params"]["uri"] == main)
        .map(|n| n["params"]["diagnostics"].clone())
        .unwrap_or(json!([]));
    assert_eq!(diagnostics, json!([]), "{diagnostics}");
    let actions = code_actions(&mut client, &main, position_of(main_text, "#[derive", 0));
    let expand = actions
        .iter()
        .find(|a| a["title"] == "Expand macros in this file")
        .unwrap_or_else(|| panic!("no expand action in {actions:?}"));
    let expanded = apply_action(main_text, &main, expand);
    assert!(expanded.contains("pub static fn answer() -> int"), "{expanded}");
    assert!(!expanded.contains("#[derive(Answer)]"), "{expanded}");
}

#[test]
fn code_action_expands_function_macro_calls() {
    let provider = "use macro::{Expr, Code};\n\nmacro twice(Expr e) -> Code {\n    return quote expr { ${e} * 2 };\n}\n";
    let main_text = "use gen::{twice};\n\nfn main() {\n    let x = twice!(21);\n}\n";
    let dir = project(
        "action-expand-fn-macro",
        &[("src/main.coil", main_text), ("src/gen.coil", provider)],
    );
    let main = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main, main_text);
    client.request("coil/sync", Value::Null);
    let actions = code_actions(&mut client, &main, position_of(main_text, "twice!", 0));
    let expand = actions
        .iter()
        .find(|a| a["title"] == "Expand macros in this file")
        .unwrap_or_else(|| panic!("no expand action in {actions:?}"));
    let expanded = apply_action(main_text, &main, expand);
    assert!(expanded.contains("let x = 21 * 2;"), "{expanded}");
}

fn hover_text(client: &mut Client, uri: &str, text: &str, needle: &str, delta: usize) -> String {
    let reply = client.request(
        "textDocument/hover",
        json!({ "textDocument": { "uri": uri }, "position": position_of(text, needle, delta) }),
    );
    reply["result"]["contents"]["value"].as_str().unwrap_or_default().to_owned()
}

/// Builtins, keywords and primitive types hover with their docs instead of
/// `unit` or a bare name; declarations show their signature and, when a
/// `use` can name them, the import row.
#[test]
fn hover_shows_signatures_docs_and_import_rows() {
    let util = "/// Doubles `a`.\n///\n/// ```\n/// # use tests::assert;\n/// assert!(twice(2) == 4);\n/// ```\nfn twice(int a) -> int {\n    return a * 2;\n}\n";
    let main = "use io::{stdout};\nuse util::{twice};\n\nfn main() {\n    let v: Vec<int> = Vec::new();\n    v.push(twice(1));\n    let s: string = \"x\";\n    for x in v {\n        let _ = x;\n    }\n    let _ = stdout();\n    let _ = Option::Some(1);\n}\n";
    let dir = project("hover-docs", &[("src/main.coil", main), ("src/util.coil", util)]);
    let main_uri = uri(&dir.join("src/main.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &main_uri, main);
    let mut hover = |needle: &str, delta: usize| hover_text(&mut client, &main_uri, main, needle, delta);

    let push = hover("push", 0);
    assert!(push.contains("pub fn push(") && push.contains("impl Vec<T>"), "{push}");
    assert!(!push.contains("Import:"), "methods are not imported: {push}");

    let new = hover("new()", 0);
    assert!(new.contains("pub static fn new()"), "{new}");

    let stdout = hover("stdout()", 0);
    assert!(stdout.contains("fn stdout() -> Stream"), "{stdout}");
    assert!(stdout.contains("**Import:** `use io::stdout;`"), "{stdout}");

    let keyword = hover("for x", 0);
    assert!(keyword.contains("```coil\nfor\n```") && keyword.contains("---"), "{keyword}");

    let primitive = hover("string =", 0);
    assert!(primitive.contains("class string") && !primitive.contains("unit"), "{primitive}");

    let some = hover("Some(1)", 0);
    assert!(some.contains("Option::Some"), "{some}");

    let twice = hover("twice(1)", 0);
    assert!(twice.contains("fn twice(int a) -> int"), "{twice}");
    assert!(twice.contains("**Import:** `use util::twice;`"), "{twice}");
    assert!(twice.contains("Doubles `a`."), "{twice}");
    assert!(
        twice.contains("```coil\nassert!(twice(2) == 4);\n```"),
        "examples render as coil with `# ` lines hidden: {twice}"
    );
}

const COVERED_SOURCE: &str = "/// Clamp `x` to `lo..=hi`.\nfn clamp(int x, int lo, int hi) -> int {\n    if x < lo {\n        return lo;\n    }\n    if x > hi {\n        return hi;\n    }\n    return x;\n}\n\nfn unused(int x) -> int {\n    let y = x * 2;\n    return y + 1;\n}\n\nclass Acc {\n    pub n: int,\n}\n\nimpl Acc {\n    pub fn add(int k) -> int {\n        return self.n + k;\n    }\n}\n";

const COVERED_TEST: &str = "use mathx::{clamp, Acc};\n\ntest(\"clamps low\") {\n    let a = new Acc(1);\n    if clamp(-1, 0, 5) + a.add(0) != 1 {\n        panic(\"bad\");\n    }\n}\n";

/// `coil test --coverage` on the two files above (line 26 is past the end).
const COVERED_LCOV: &str = "TN:\nSF:src/mathx.coil\nDA:3,1\nDA:4,1\nDA:6,0\nDA:7,0\nDA:9,0\nDA:13,0\nDA:14,0\nDA:23,3\nDA:26,0\nLF:9\nLH:3\nend_of_record\n";

fn code_lens_titles(client: &mut Client, uri: &str) -> Vec<String> {
    let reply = client.request("textDocument/codeLens", json!({ "textDocument": { "uri": uri } }));
    reply["result"]
        .as_array()
        .map(|lenses| {
            lenses
                .iter()
                .map(|lens| lens["command"]["title"].as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// The last diagnostics published for `uri` from `coil coverage`.
fn coverage_hints(client: &Client, uri: &str) -> Vec<Value> {
    client
        .notifications
        .iter()
        .rev()
        .find(|n| n["method"] == "textDocument/publishDiagnostics" && n["params"]["uri"] == uri)
        .and_then(|n| n["params"]["diagnostics"].as_array())
        .map(|diagnostics| {
            diagnostics
                .iter()
                .filter(|d| d["source"] == "coil coverage")
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Coverage from an existing tracefile shows as hints (never faded), code
/// lenses and a hover row; an edit hides it until the tests run again.
#[test]
fn coverage_shows_as_hints_lenses_and_hover() {
    let dir = project(
        "coverage",
        &[
            ("src/mathx.coil", COVERED_SOURCE),
            ("tests/clamp.coil", COVERED_TEST),
            ("target/coverage/lcov.info", COVERED_LCOV),
        ],
    );
    let src_uri = uri(&dir.join("src/mathx.coil"));
    let test_uri = uri(&dir.join("tests/clamp.coil"));
    let mut client = Client::spawn(&dir);
    open(&mut client, &src_uri, COVERED_SOURCE);

    assert_eq!(
        code_lens_titles(&mut client, &src_uri),
        ["covered 2/5 lines (40%)", "not covered by tests", "covered 1/1 lines (100%)"]
    );
    let hints = coverage_hints(&client, &src_uri);
    let messages: Vec<&str> = hints.iter().map(|d| d["message"].as_str().unwrap()).collect();
    assert_eq!(
        messages,
        [
            "`clamp` has low test coverage: 2/5 lines (40%). Coverage could be improved.",
            "`unused` has low test coverage: 0/2 lines (0%). Coverage could be improved.",
            "Lines 6-9 not covered by tests.",
        ]
    );
    for hint in &hints {
        assert_eq!(hint["severity"], 4, "hint severity: {hint}");
        assert!(hint.get("tags").is_none_or(Value::is_null), "never faded: {hint}");
    }
    assert_eq!(hints[0]["range"]["start"], json!({ "line": 1, "character": 3 }));
    assert_eq!(hints[2]["range"]["start"], json!({ "line": 5, "character": 4 }));

    open(&mut client, &test_uri, COVERED_TEST);
    let clamp = hover_text(&mut client, &test_uri, COVERED_TEST, "clamp(-1", 0);
    assert!(clamp.contains("**Coverage:** 2/5 lines (40%)"), "{clamp}");
    assert!(clamp.find("Coverage:") < clamp.find("Clamp `x`"), "above the docs: {clamp}");
    assert!(code_lens_titles(&mut client, &test_uri).is_empty(), "test files are not measured");

    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": src_uri, "version": 2 },
            "contentChanges": [{ "text": format!("\n{COVERED_SOURCE}") }],
        }),
    );
    assert!(code_lens_titles(&mut client, &src_uri).is_empty(), "stale after an edit");
    assert!(coverage_hints(&client, &src_uri).is_empty(), "stale after an edit");
}

/// A tracefile written while the server runs is picked up without a
/// request, and clients that support it are asked to refresh lenses.
#[test]
fn coverage_tracefile_is_watched() {
    let dir = project("coverage-watch", &[("src/mathx.coil", COVERED_SOURCE)]);
    let src_uri = uri(&dir.join("src/mathx.coil"));
    let mut client = Client::spawn_init(
        &[],
        json!({
            "rootUri": uri(&dir),
            "capabilities": { "workspace": { "codeLens": { "refreshSupport": true } } },
        }),
    );
    open(&mut client, &src_uri, COVERED_SOURCE);
    assert!(code_lens_titles(&mut client, &src_uri).is_empty());

    std::fs::create_dir_all(dir.join("target/coverage")).unwrap();
    std::fs::write(dir.join("target/coverage/lcov.info"), COVERED_LCOV).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while coverage_hints(&client, &src_uri).is_empty() {
        assert!(std::time::Instant::now() < deadline, "tracefile not picked up");
        std::thread::sleep(std::time::Duration::from_millis(250));
        // Any round trip collects what the server sent meanwhile.
        client.request("textDocument/documentSymbol", json!({ "textDocument": { "uri": src_uri } }));
    }
    assert!(
        client.notifications.iter().any(|n| n["method"] == "workspace/codeLens/refresh"),
        "lens refresh requested"
    );
    assert_eq!(code_lens_titles(&mut client, &src_uri).len(), 3);
}

/// `initializationOptions.coverage: false` turns it off.
#[test]
fn coverage_can_be_turned_off() {
    let dir = project(
        "coverage-off",
        &[("src/mathx.coil", COVERED_SOURCE), ("target/coverage/lcov.info", COVERED_LCOV)],
    );
    let src_uri = uri(&dir.join("src/mathx.coil"));
    let mut client = Client::spawn_init(
        &[],
        json!({ "rootUri": uri(&dir), "capabilities": {}, "initializationOptions": { "coverage": false } }),
    );
    open(&mut client, &src_uri, COVERED_SOURCE);
    assert!(code_lens_titles(&mut client, &src_uri).is_empty());
    assert!(coverage_hints(&client, &src_uri).is_empty());
}

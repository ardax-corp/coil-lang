//! The package cache (#3575): `coil package` of a program that did not
//! change links the code it kept instead of compiling again.

use std::path::PathBuf;
use std::process::{Command, Output};

const APP: &str = "use io::sync::println;\nuse string::format;\nuse part::twice;\n\nfn main() {\n    let _ = println(format(\"%i\", twice(21)));\n}\n";
const PART: &str = "fn twice(int n) -> int {\n    return n * 2;\n}\n";

struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("coil-package-cache-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("temp dir");
        let project = Self(dir);
        project.write("src/app.coil", APP);
        project.write("src/part.coil", PART);
        project
    }

    fn write(&self, file: &str, text: &str) {
        std::fs::write(self.0.join(file), text).expect("write source");
    }

    /// `coil package` of the program with `args`; its output goes to `out`.
    fn package(&self, out: &str, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_coil"));
        cmd.arg("package");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        let o = cmd
            .current_dir(&self.0)
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .env("COIL_NATIVE_STATS", "1")
            .args(["--root", "src", "src/app.coil", "-o", out])
            .args(args)
            .output()
            .expect("spawn coil package");
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        o
    }

    /// Whether packaging with `args` reused what an earlier one kept.
    fn reuses(&self, out: &str, args: &[&str]) -> bool {
        kept(&self.package(out, args))
    }

    fn read(&self, file: &str) -> Vec<u8> {
        std::fs::read(self.0.join(file)).expect("read output")
    }

    fn prints(&self, exe: &str) -> String {
        let o = Command::new(self.0.join(exe)).output().expect("run the package");
        assert!(o.status.success(), "{o:?}");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn kept(o: &Output) -> bool {
    String::from_utf8_lossy(&o.stderr).lines().any(|l| l == "native: code from the package cache")
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

#[test]
fn an_unchanged_program_is_only_linked_again() {
    let p = Project::new("unchanged");
    // The output beside the entry's directory, and in it: writing it there
    // is no change to the program.
    for out in [exe("app"), exe("src/app")] {
        p.write("src/app.coil", &format!("{APP}// {out}\n"));
        assert!(!p.reuses(&out, &[]));
        assert_eq!(p.prints(&out), "42");
        std::fs::remove_file(p.0.join("app")).ok();
        assert!(p.reuses(&out, &[]), "{out}");
        assert_eq!(p.prints(&out), "42");
    }
    // What only the link sees.
    assert!(p.reuses(&exe("src/app"), &["--strip-symbols", "all"]));
    assert!(!p.reuses(&exe("src/app"), &["--no-build-cache"]));
}

#[test]
fn a_change_compiles_again() {
    let p = Project::new("changed");
    let app = exe("app");
    assert!(!p.reuses(&app, &[]));
    // An imported module.
    p.write("src/part.coil", &PART.replace("* 2", "* 3"));
    assert!(!p.reuses(&app, &[]));
    assert_eq!(p.prints(&app), "63");
    // Flags that change the code.
    for args in [&["-O", "0"][..], &["-g0"], &["--memory", "arena"]] {
        assert!(!p.reuses(&app, args), "{args:?}");
        assert!(p.reuses(&app, args), "{args:?}");
        assert_eq!(p.prints(&app), "63");
    }
    // A damaged entry is no entry.
    for entry in std::fs::read_dir(p.0.join("cache/coil/package")).expect("the package cache") {
        let path = entry.expect("entry").path();
        let bytes = std::fs::read(&path).expect("read entry");
        std::fs::write(&path, &bytes[..bytes.len() / 2]).expect("damage entry");
    }
    assert!(!p.reuses(&app, &[]));
    assert_eq!(p.prints(&app), "63");
}

#[test]
fn a_kept_package_repeats_its_warnings() {
    let p = Project::new("warnings");
    p.write("src/app.coil", &APP.replace("fn main() {\n", "fn main() {\n    let n = 0;\n    let f = fn () use (mut n) { n += 1; };\n    f();\n"));
    let shown = |o: &Output| String::from_utf8_lossy(&o.stderr).lines().filter(|l| !l.starts_with("native:")).collect::<Vec<_>>().join("\n");
    let (first, second) = (p.package(&exe("app"), &[]), p.package(&exe("app"), &[]));
    assert!(kept(&second));
    assert!(shown(&first).contains("changes the closure's"), "{}", shown(&first));
    assert_eq!(shown(&first), shown(&second));
}

#[test]
fn a_kept_library_has_its_header() {
    let p = Project::new("library");
    p.write("src/app.coil", "use part::twice;\n\nextern fn twice_of(int n) -> int {\n    return twice(n);\n}\n");
    assert!(!p.reuses("libapp.a", &["--emit", "lib"]));
    let (library, header) = (p.read("libapp.a"), p.read("app.h"));
    assert!(String::from_utf8_lossy(&header).contains("twice_of"));
    std::fs::remove_file(p.0.join("app.h")).expect("remove header");
    assert!(p.reuses("libapp.a", &["--emit", "lib"]));
    assert_eq!(p.read("app.h"), header);
    assert_eq!(p.read("libapp.a").len(), library.len());
}

#[test]
fn a_kept_wasm_module_is_the_same() {
    let p = Project::new("wasm");
    let args = ["--target", "wasm32-wasip1"];
    assert!(!p.reuses("app.wasm", &args));
    let module = p.read("app.wasm");
    assert!(p.reuses("app.wasm", &args));
    assert_eq!(p.read("app.wasm"), module);
    // The host's executable has its own entry.
    assert!(!p.reuses(&exe("app"), &[]));
    assert!(p.reuses("app.wasm", &args));
}

/// The payload holds the digest of each library the program opens, so a
/// new build of one is compiled in.
#[test]
#[cfg(target_os = "linux")]
fn a_changed_native_library_compiles_again() {
    let p = Project::new("native");
    let build = |k: u32| {
        std::fs::create_dir_all(p.0.join("lib")).expect("lib dir");
        p.write("k.c", &format!("long k(void) {{ return {k}; }}\n"));
        let ok = Command::new("cc").current_dir(&p.0).args(["-shared", "-fPIC", "-o", "lib/libk.so", "k.c"]).status().expect("run cc").success();
        assert!(ok);
    };
    p.write("src/app.coil", "use io::sync::println;\nuse string::format;\n\nextern \"k\" {\n    fn k() -> int;\n}\n\nfn main() {\n    let _ = println(format(\"%i\", k()));\n}\n");
    let args = ["--allow-dload", "k", "--ffi-native", "name=k,version=1,path=lib"];
    let run = || {
        let o = Command::new(p.0.join("app")).env("LD_LIBRARY_PATH", p.0.join("lib")).output().expect("run the package");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    build(1);
    assert!(!p.reuses("app", &args));
    assert!(p.reuses("app", &args));
    assert_eq!(run(), "1");
    build(2);
    assert!(!p.reuses("app", &args));
    assert_eq!(run(), "2");
}

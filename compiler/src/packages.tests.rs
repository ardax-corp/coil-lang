use super::*;

/// A scratch tree: `files` are paths relative to it.
fn tree(name: &str, files: &[&str]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("coil_packages_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for f in files {
        let path = dir.join(f);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "// empty\n").unwrap();
    }
    dir
}

fn segs(path: &str) -> Vec<String> {
    path.split("::").map(str::to_string).collect()
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn parse_rejects_bad_specs() {
    let cwd = Path::new("/w");
    assert!(Packages::parse(&strs(&["std"]), &[], cwd).is_err());
    assert!(Packages::parse(&strs(&["1x=/a"]), &[], cwd).is_err());
    assert!(Packages::parse(&strs(&["a=/a"]), &strs(&["b"]), cwd).is_err());
    assert!(Packages::parse(&strs(&["a=/a"]), &strs(&["a:bad-prefix"]), cwd).is_err());
    assert!(Packages::parse(&strs(&["a=/a"]), &strs(&["a/a"]), cwd).is_err());
    assert!(Packages::parse(&strs(&["a=/a", "b=/b"]), &strs(&["a:p", "b:p"]), cwd).is_err());
    assert!(Packages::parse(&strs(&["a=/a"]), &strs(&["a:p", "a:q"]), cwd).is_err());
    let ok = Packages::parse(&strs(&["a=/a", "a=/a2", "b=rel"]), &strs(&["a:p", "a:p", "b", "b/a:q"]), cwd).unwrap();
    assert_eq!(ok.packages[0].dirs, vec![PathBuf::from("/a"), PathBuf::from("/a2")]);
    assert_eq!(ok.packages[1].dirs, vec![PathBuf::from("/w/rel")]);
    assert_eq!(ok.packages[0].canon.as_deref(), Some("p"));
    assert_eq!(ok.packages[1].canon, None);
}

#[test]
fn prefixed_dependency_is_named_with_the_prefix_everywhere() {
    let root = tree("prefix", &["app/main.coil", "std/io/sync.coil", "lib/json.coil"]);
    let packages = Packages::parse(
        &strs(&[&format!("stdlib={}", root.join("std").display()), &format!("json={}", root.join("lib").display())]),
        &strs(&["stdlib:stdlib", "json"]),
        &root,
    )
    .unwrap();
    let roots = vec![root.join("app")];
    let app = root.join("app/main.coil");
    let lib = root.join("lib/json.coil");
    // The project writes the prefix; the library, which declares nothing,
    // writes the plain path. Both name `stdlib::io::sync`.
    let want = UseOutcome::Rewrite(segs("stdlib::io::sync::println"));
    assert_eq!(packages.canonical_use(&roots, &root, &app, &segs("stdlib::io::sync::println")), want);
    assert_eq!(packages.canonical_use(&roots, &root, &lib, &segs("io::sync::println")), want);
    assert_eq!(
        packages.namespace_of(&roots, &root, &root.join("std/io/sync.coil")).as_deref(),
        Some("stdlib::io::sync")
    );
    assert_eq!(
        packages.resolve(&roots, &root, &segs("stdlib::io::sync::println")),
        Some(root.join("std/io/sync.coil"))
    );
    // Without the prefix the project does not see it, and is told so.
    assert!(matches!(
        packages.canonical_use(&roots, &root, &app, &segs("io::sync::println")),
        UseOutcome::Error(..)
    ));
    // The bare prefix is not a module.
    assert!(matches!(packages.canonical_use(&roots, &root, &app, &segs("stdlib")), UseOutcome::Error(..)));
    // An unprefixed dependency keeps its names.
    assert_eq!(
        packages.canonical_use(&roots, &root, &app, &segs("json::parse")),
        UseOutcome::Rewrite(segs("json::parse"))
    );
}

#[test]
fn a_package_prefix_does_not_leak_into_the_project() {
    let root = tree("noleak", &["app/main.coil", "app/io/sync.coil", "std/io/sync.coil", "lib/json.coil", "time/time.coil"]);
    let packages = Packages::parse(
        &strs(&[
            &format!("stdlib={}", root.join("std").display()),
            &format!("json={}", root.join("lib").display()),
            &format!("time={}", root.join("time").display()),
        ]),
        &strs(&["stdlib:stdlib", "json", "json/stdlib:s", "json/time"]),
        &root,
    )
    .unwrap();
    let roots = vec![root.join("app")];
    let app = root.join("app/main.coil");
    let lib = root.join("lib/json.coil");
    // json's own prefix `s` for the stdlib means nothing to the project.
    assert_eq!(packages.canonical_use(&roots, &root, &app, &segs("s::io::sync::println")), UseOutcome::Keep);
    assert_eq!(
        packages.canonical_use(&roots, &root, &lib, &segs("s::io::sync::println")),
        UseOutcome::Rewrite(segs("stdlib::io::sync::println"))
    );
    // The project's own `io::sync` stays its own.
    assert_eq!(packages.canonical_use(&roots, &root, &app, &segs("io::sync::f")), UseOutcome::Keep);
    // json's dependency `time` is not the project's.
    assert!(matches!(packages.canonical_use(&roots, &root, &app, &segs("time::now")), UseOutcome::Error(..)));
    assert_eq!(
        packages.canonical_use(&roots, &root, &lib, &segs("time::now")),
        UseOutcome::Rewrite(segs("time::now"))
    );
}

#[test]
fn two_unprefixed_packages_with_one_module_fail() {
    let root = tree("clash", &["app/main.coil", "a/util.coil", "b/util.coil"]);
    let packages = Packages::parse(
        &strs(&[&format!("a={}", root.join("a").display()), &format!("b={}", root.join("b").display())]),
        &strs(&["a", "b"]),
        &root,
    )
    .unwrap();
    let roots = vec![root.join("app")];
    let app = root.join("app/main.coil");
    assert!(matches!(packages.canonical_use(&roots, &root, &app, &segs("util::f")), UseOutcome::Error(..)));

    let packages = Packages::parse(
        &strs(&[&format!("a={}", root.join("a").display()), &format!("b={}", root.join("b").display())]),
        &strs(&["a", "b:bee"]),
        &root,
    )
    .unwrap();
    assert_eq!(
        packages.canonical_use(&roots, &root, &app, &segs("util::f")),
        UseOutcome::Rewrite(segs("util::f"))
    );
    assert_eq!(
        packages.canonical_use(&roots, &root, &app, &segs("bee::util::f")),
        UseOutcome::Rewrite(segs("bee::util::f"))
    );
}

#[test]
fn a_package_module_named_like_a_project_module_asks_for_a_prefix() {
    let root = tree("same_name", &["app/main.coil", "app/log.coil", "logpkg/log.coil", "lib/lib.coil"]);
    let packages = Packages::parse(
        &strs(&[&format!("log={}", root.join("logpkg").display()), &format!("lib={}", root.join("lib").display())]),
        &strs(&["lib", "lib/log"]),
        &root,
    )
    .unwrap();
    let roots = vec![root.join("app")];
    let lib = root.join("lib/lib.coil");
    // The library's `log` would share the name `log` with the project's.
    assert!(matches!(packages.canonical_use(&roots, &root, &lib, &segs("log::info")), UseOutcome::Error(..)));
    let packages = Packages::parse(
        &strs(&[&format!("log={}", root.join("logpkg").display()), &format!("lib={}", root.join("lib").display())]),
        &strs(&["lib", "lib/log", "log:logging"]),
        &root,
    )
    .unwrap();
    assert_eq!(
        packages.canonical_use(&roots, &root, &lib, &segs("log::info")),
        UseOutcome::Rewrite(segs("logging::log::info"))
    );
}

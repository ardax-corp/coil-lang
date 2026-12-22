use super::*;

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("coil-doc-app-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Which of the project's items link to `shapes`' `area`, with `extra` flags.
fn linking_items(dir: &Path, extra: &[&str]) -> Vec<String> {
    let out = dir.join("out");
    let _ = std::fs::remove_dir_all(&out);
    let mut args: Vec<String> = ["coil-doc", "--quiet", "--name", "app", "--format", "json", "-o"].map(String::from).to_vec();
    args.push(out.display().to_string());
    args.push(dir.join("app").display().to_string());
    args.push("--root".into());
    args.push(format!("shapes={}", dir.join("shapes").display()));
    args.extend(extra.iter().map(|s| s.to_string()));
    assert_eq!(run(&args), 0);
    let json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(out.join("docs.json")).unwrap()).unwrap();
    let app = json["libraries"].as_array().unwrap().iter().find(|l| l["key"] == "app").unwrap();
    app["modules"][0]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|it| it["docs"]["linked"].as_str().unwrap_or("").contains("(item:shapes/point::area)"))
        .map(|it| it["name"].as_str().unwrap().to_owned())
        .collect()
}

/// `--dep shapes:sh`: the project's docs link `sh::point::area` to the
/// `shapes` library and no longer reach it unprefixed.
#[test]
fn a_prefixed_dependency_is_linked_through_its_prefix() {
    let dir = scratch("prefix");
    std::fs::create_dir_all(dir.join("app")).unwrap();
    std::fs::create_dir_all(dir.join("shapes")).unwrap();
    std::fs::write(dir.join("shapes/point.coil"), "/// The area.\nfn area() -> int {\n    return 4;\n}\n").unwrap();
    std::fs::write(
        dir.join("app/main.coil"),
        "/// Prefixed `sh::point::area`.\nfn prefixed() {}\n\n/// Plain `point::area`.\nfn plain() {}\n",
    )
    .unwrap();
    assert_eq!(linking_items(&dir, &[]), vec!["plain".to_string()]);
    assert_eq!(linking_items(&dir, &["--dep", "shapes:sh"]), vec!["prefixed".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dep_specs_parse() {
    assert_eq!(parse_dep("stdlib:std").unwrap(), (String::new(), "stdlib".into(), "std".into()));
    assert_eq!(parse_dep("json/stdlib:s").unwrap(), ("json".into(), "stdlib".into(), "s".into()));
    assert!(parse_dep("stdlib").is_err());
    assert!(parse_dep("stdlib:a::b").is_err());
}

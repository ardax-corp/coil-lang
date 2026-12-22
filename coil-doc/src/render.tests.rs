use super::*;
use crate::assemble::assemble;
use crate::library::{LibrarySpec, build};
use crate::model::Origin;

#[test]
fn relative_paths() {
    assert_eq!(relative("a/b/c.md", "a/d.md"), "../d.md");
    assert_eq!(relative("index.md", "a/b.md"), "a/b.md");
    assert_eq!(relative("a/b.md", "a/b/c.md"), "b/c.md");
    assert_eq!(relative("a/x/y.md", "b/z.md"), "../../b/z.md");
}

fn sample_set(dir: &Path) -> DocSet {
    let src = dir.join("src");
    std::fs::create_dir_all(src.join("geo")).unwrap();
    std::fs::write(
        src.join("geo/shapes.coil"),
        "//! Shapes and their areas.\n\n/// A point. See `area` and `Shape::Circle`.\nclass Point {\n    /// Across.\n    pub x: float,\n}\n\nimpl Point {\n    /// The origin.\n    pub static fn origin() -> Point {\n        return new Point(0.0);\n    }\n}\n\n/// A shape.\nenum Shape {\n    /// Round.\n    Circle(float),\n}\n\n/// The area of `s`.\n///\n/// # Examples\n///\n/// ```\n/// # use geo::shapes::{area, Shape};\n/// let a = area(Shape::Circle(1.0));\n/// ```\nfn area(Shape s) -> float {\n    return 0.0;\n}\n\nfn helper() {}\n",
    )
    .unwrap();
    let spec = LibrarySpec {
        key: "geo".into(),
        name: "Geo".into(),
        origin: Origin::Project,
        repo: None,
        commit: None,
        root: Some(src.clone()),
        files: Vec::new(),
        repo_dir: dir.to_path_buf(),
        source_url: Some("https://example.com/{commit}/{path}#L{line}".into()),
        intros: None,
        deps: Vec::new(),
        prefixes: Default::default(),
        builtins: None,
        all: false,
        auto_modules: Vec::new(),
        out: String::new(),
        base_url: "/api".into(),
        vars: Default::default(),
        external: false,
    };
    assemble(&[build(spec).unwrap()])
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("coil-doc-render-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn markdown_theme_writes_linked_pages() {
    let dir = scratch("md");
    let set = sample_set(&dir);
    let theme = Theme::load("markdown", None).unwrap();
    let opts = RenderOptions { out: dir.join("out"), vars: Default::default(), css: Vec::new(), title: None };
    let r = Renderer::new(&set, theme, &opts).unwrap();
    r.write_all(&set, &opts).unwrap();
    let read = |p: &str| std::fs::read_to_string(dir.join("out").join(p)).unwrap();
    let point = read("geo/shapes/Point.md");
    assert!(point.contains("[`area`](area.md)"), "{point}");
    assert!(point.contains("[`Shape::Circle`](Shape.md#variant-circle)"), "{point}");
    assert!(point.contains("| [`origin`](Point/origin.md) | The origin. |"), "{point}");
    assert!(point.contains("[Source](https://example.com/main/src/geo/shapes.coil#L4)"), "{point}");
    let module = read("geo/shapes/index.md");
    assert!(module.contains("Shapes and their areas."), "{module}");
    assert!(!module.contains("helper"), "undocumented items stay out: {module}");
    let area = read("geo/shapes/area.md");
    assert!(area.contains("use geo::shapes::{area, Shape};"), "hidden lines are shown: {area}");
    assert!(read("geo/index.md").contains("[`geo::shapes`](shapes/index.md)"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn html_theme_and_overrides() {
    let dir = scratch("html");
    let set = sample_set(&dir);
    std::fs::create_dir_all(dir.join("tpl")).unwrap();
    std::fs::write(dir.join("tpl/index.j2"), "custom {{ title }} {{ vars.accent }}").unwrap();
    let theme = Theme::load("default", Some(&dir.join("tpl"))).unwrap();
    let mut vars = serde_json::Map::new();
    vars.insert("accent".into(), "red".into());
    let opts = RenderOptions { out: dir.join("out"), vars, css: Vec::new(), title: Some("T".into()) };
    let r = Renderer::new(&set, theme, &opts).unwrap();
    r.write_all(&set, &opts).unwrap();
    let read = |p: &str| std::fs::read_to_string(dir.join("out").join(p)).unwrap();
    assert_eq!(read("index.html"), "custom T red");
    let point = read("geo/shapes/Point.html");
    assert!(point.contains("<a href=\"area.html\"><code>area</code></a>"), "{point}");
    assert!(point.contains("--accent: red;"));
    assert!(read("static/search-index.js").contains("geo::shapes::Point"));
    assert!(dir.join("out/static/coil-doc.css").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn absolute_links_use_the_base_url() {
    let dir = scratch("abs");
    let set = sample_set(&dir);
    std::fs::create_dir_all(dir.join("theme")).unwrap();
    std::fs::write(dir.join("theme/theme.toml"), "extends = \"markdown\"\nlinks = \"absolute\"\n").unwrap();
    let theme = Theme::load(&dir.join("theme").to_string_lossy(), None).unwrap();
    let opts = RenderOptions { out: dir.join("out"), vars: Default::default(), css: Vec::new(), title: None };
    let r = Renderer::new(&set, theme, &opts).unwrap();
    r.write_all(&set, &opts).unwrap();
    let point = std::fs::read_to_string(dir.join("out/geo/shapes/Point.md")).unwrap();
    assert!(point.contains("[`area`](/api/geo/shapes/area)"), "{point}");
    assert!(point.contains("In [`geo::shapes`](/api/geo/shapes)."), "{point}");
    let _ = std::fs::remove_dir_all(&dir);
}

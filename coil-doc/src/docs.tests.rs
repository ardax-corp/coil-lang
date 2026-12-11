use super::*;

#[test]
fn splits_summary_body_and_sections() {
    let raw = "Adds two\nnumbers.\n\nMore text.\n\n```\nlet a = 1;\n\nlet b = 2;\n```\n\n# Panics\n\nNever.\n# Examples\n\n```coil\n# let z = 0;\nassert(add(1, 2) == 3);\n```";
    let (summary, body, sections) = split(raw);
    assert_eq!(summary, "Adds two numbers.");
    assert!(body.starts_with("More text."));
    assert!(body.contains("let b = 2;"));
    assert_eq!(sections.len(), 2);
    assert_eq!(sections[0], ("Panics".to_owned(), "Never.".to_owned()));
    let ex = examples(raw);
    assert_eq!(ex.len(), 2);
    assert_eq!(ex[1].code, "assert(add(1, 2) == 3);");
}

#[test]
fn heading_inside_fence_is_code() {
    let (_, body, sections) = split("Sum.\n\n```\n# not a heading\n```");
    assert!(sections.is_empty());
    assert!(body.contains("# not a heading"));
}

#[test]
fn links_code_spans() {
    let mut resolve = |c: &str| (c == "Vec" || c == "Vec::push").then(|| c.replace("::", "/"));
    let (out, ids) = link(
        "Use `Vec` or `Vec::push`, not `x`; [`Vec`](http://e) stays.\n```\n`Vec`\n```",
        &mut resolve,
    );
    assert_eq!(
        out,
        "Use [`Vec`](item:Vec) or [`Vec::push`](item:Vec/push), not `x`; [`Vec`](http://e) stays.\n```\n`Vec`\n```"
    );
    assert_eq!(ids, vec!["Vec", "Vec/push"]);
}

#[test]
fn compile_fail_mode() {
    let ex = examples("```compile_fail\nlet x: int = \"s\";\n```");
    assert_eq!(ex[0].mode, "compile_fail");
}

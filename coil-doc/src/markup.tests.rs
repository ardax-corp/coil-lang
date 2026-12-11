use super::*;

#[test]
fn prepare_rewrites_links_and_fences() {
    let md = "See [`Vec`](item:lang/prelude::Vec) and [`x`](item:nope).\n```no_run\n# use a::b;\nb();\n```";
    let out = prepare(md, &mut |id| (id == "lang/prelude::Vec").then(|| "/r/prelude/Vec".to_owned()));
    assert_eq!(out, "See [`Vec`](/r/prelude/Vec) and `x`.\n```coil\nuse a::b;\nb();\n```");
}

#[test]
fn first_sentence_skips_code() {
    assert_eq!(first_sentence("Calls `a.b()` first. Then more."), "Calls `a.b()` first.");
    assert_eq!(first_sentence("No stop"), "No stop");
}

#[test]
fn plain_strips_markup() {
    assert_eq!(plain("A [`b`](x) and  `c`."), "A b and c.");
}

#[test]
fn highlights_coil() {
    let html = highlight("let x: int = 1; // hi\nprintln!(\"s\");");
    assert!(html.contains("<span class=\"tok-kw\">let</span>"));
    assert!(html.contains("<span class=\"tok-ty\">int</span>"));
    assert!(html.contains("<span class=\"tok-num\">1</span>"));
    assert!(html.contains("<span class=\"tok-com\">// hi</span>"));
    assert!(html.contains("<span class=\"tok-mac\">println!</span>"));
    assert!(html.contains("<span class=\"tok-str\">&quot;s&quot;</span>"));
}

#[test]
fn html_headings_get_ids() {
    let html = to_html("## Some Heading\n\ntext");
    assert!(html.contains("<h2 id=\"some-heading\">"), "{html}");
}

#[test]
fn roff_and_ansi() {
    let md = "Para with `code`.\n\n## Examples\n\n```coil\nlet a = 1;\n```\n\n- one\n- two";
    let roff = to_roff(md);
    assert!(roff.contains(".SS Examples"));
    assert!(roff.contains(".EX\nlet a = 1;\n.EE"));
    assert!(roff.contains("\\fBcode\\fR"));
    let text = to_ansi(md, Style { color: false, width: 80 });
    assert!(text.contains("Para with `code`."));
    assert!(text.contains("    let a = 1;"));
    assert!(text.contains("• one"));
}

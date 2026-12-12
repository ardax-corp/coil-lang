//! Which `unwrap_or` fallbacks move into their arm.

use super::*;
use crate::hir::build_module;
use crate::typechecking::infer::Checker;
use crate::typechecking::subst::apply_ty_prune;

/// How many `unwrap_or` calls `f` keeps after the pass (`None`: it
/// changed nothing).
fn kept_after(src: &str) -> Option<usize> {
    let owned = Box::leak(src.to_string().into_boxed_str());
    let ast = parser::Pratt::default().parse(owned).expect("parse");
    let mut checker = Checker::new();
    let _ = checker.check_program(&ast);
    let sidecar = checker.typed_sidecar();
    let module = build_module(&checker, &sidecar, "", &ast);
    let body = module.bodies.into_iter().find(|b| b.name == "f").expect("body");
    let out = lazy_fallbacks(&body, |e, v| checker.tag_for(e, v), |t| apply_ty_prune(checker.subst(), t))?;
    let mut n = 0;
    let mut stack = vec![out.root.expect("root")];
    while let Some(id) = stack.pop() {
        n += usize::from(matches!(&out.expr(id).kind, HirKind::Call { callee: Callee::Method { name }, .. } if name == "unwrap_or"));
        stack.extend(out.children(id));
    }
    Some(n)
}

const ITEM: &str = "class Item { pub id: int, name: string, }\n";

#[test]
fn a_made_object_moves_into_the_none_arm() {
    let src = format!("{ITEM}fn f(Option<Item> o) -> int {{ return o.unwrap_or(new Item(-1, \"\")).id; }}");
    assert_eq!(kept_after(&src), Some(0));
}

#[test]
fn a_result_and_a_local_move_too() {
    let src = format!("{ITEM}fn f(Result<Item, string> r, Item d) -> int {{ return r.unwrap_or(d).id; }}");
    assert_eq!(kept_after(&src), Some(0));
}

#[test]
fn a_fallback_that_runs_code_stays() {
    let call = format!("{ITEM}fn g() -> Item {{ return new Item(0, \"\"); }}\nfn f(Option<Item> o) -> int {{ return o.unwrap_or(g()).id; }}");
    assert_eq!(kept_after(&call), None);
    let div = "fn f(Option<int> o, int k) -> int { return o.unwrap_or(10 / k); }";
    assert_eq!(kept_after(div), None);
    let index = "fn f(Option<int> o, Vec<int> v) -> int { return o.unwrap_or(v[3]); }";
    assert_eq!(kept_after(index), None);
}
